//! Fast binary wire codec (`CEXE`) for pre-lowered synchronous Typed SSA MIR
//! (`Vec<nested::Function>`), powering the `EXEC` fast-path section inside
//! `CPL2` / `CPS2` / `CELX1` standalone packages.
//!
//! At runtime startup, decoding `CEXE` reconstructs `Vec<nested::Function>` in
//! a single linear pass (re-interning `AtomId`s via a contiguous `STRT` table
//! and re-registering any O(1) `ConstTable`s), bypassing lexing, parsing,
//! module linking, generic specialization, HIR typecheck, effect/ownership
//! passes, and AST->MIR lowering completely.

use std::collections::HashMap;
use std::sync::Arc;

use celc_parser::bitwise::Bitwise;
use celc_parser::ccm_codec::{
    get_var_u32, get_var_u64, get_zigzag_i64, put_var_u32, put_var_u64, put_zigzag_i64,
    StringTableBuilder, StringTableView, COMPILER_ABI,
};
use celc_parser::float::{FloatKind, FloatValue};
use celc_parser::narrow::NarrowInt;
use celc_parser::wide::{WideInt, WideValue};
use celc_parser::SourceLoc;

use crate::atom::AtomId;
use crate::const_table::{self, ConstTable, Storage};
use crate::nested::{BasicBlock, Binary, Block, Exit, Function, Op, Reg, Signature, TextQuery, Unary};
use crate::ordered_map::OrderedMap;
use crate::sum_layout::{SharedBytes, SharedVec, SumVariant, Value, ValueShape};

pub const CEXE_MAGIC: &[u8; 4] = b"CEXE";
/// Increment whenever `encode_sync_functions` changes the `CEXE` MIR wire layout
/// (v2 adds per-function `borrowed_params` flags).
pub const CEXE_FORMAT_VERSION: u16 = 3;
pub const CEXE_WIRE_ABI: u32 = COMPILER_ABI ^ ((CEXE_FORMAT_VERSION as u32) << 16);
const MAX_WIRE_ITEMS: usize = 4_000_000;

#[inline]
fn read_u8(bytes: &[u8], pos: &mut usize) -> Result<u8, String> {
    let &b = bytes.get(*pos).ok_or("unexpected EOF in CEXE")?;
    *pos += 1;
    Ok(b)
}

fn encode_shape(shape: &ValueShape, strings: &mut StringTableBuilder, out: &mut Vec<u8>) {
    match shape {
        ValueShape::I64 => out.push(1),
        ValueShape::U64 => out.push(2),
        ValueShape::Narrow(k) => {
            out.push(3);
            out.push(match k {
                NarrowInt::I8 => 1,
                NarrowInt::U8 => 2,
                NarrowInt::I16 => 3,
                NarrowInt::U16 => 4,
                NarrowInt::I32 => 5,
                NarrowInt::U32 => 6,
            });
        }
        ValueShape::Wide(w) => {
            out.push(4);
            out.push(match w {
                WideInt::I128 => 1,
                WideInt::U128 => 2,
            });
        }
        ValueShape::Float(f) => {
            out.push(5);
            out.push(match f {
                FloatKind::F32 => 1,
                FloatKind::F64 => 2,
            });
        }
        ValueShape::Bool => out.push(6),
        ValueShape::Char => out.push(7),
        ValueShape::Text => out.push(8),
        ValueShape::HeapText => out.push(9),
        ValueShape::Atom => out.push(10),
        ValueShape::Vector(inner) => {
            out.push(11);
            encode_shape(inner, strings, out);
        }
        ValueShape::Map(inner) => {
            out.push(12);
            encode_shape(inner, strings, out);
        }
        ValueShape::Binary => out.push(13),
        ValueShape::Array(inner, len) => {
            out.push(14);
            encode_shape(inner, strings, out);
            put_var_u64(out, *len as u64);
        }
        ValueShape::Slice(inner) => {
            out.push(15);
            encode_shape(inner, strings, out);
        }
        ValueShape::Option(inner) => {
            out.push(16);
            encode_shape(inner, strings, out);
        }
        ValueShape::Result(ok, err) => {
            out.push(17);
            encode_shape(ok, strings, out);
            encode_shape(err, strings, out);
        }
        ValueShape::Struct { name, fields } => {
            out.push(18);
            put_var_u32(out, strings.intern(name));
            put_var_u32(out, fields.len() as u32);
            for (fname, fshape) in fields {
                put_var_u32(out, strings.intern(fname));
                encode_shape(fshape, strings, out);
            }
        }
        ValueShape::Enum { name, variants } => {
            out.push(19);
            put_var_u32(out, strings.intern(name));
            put_var_u32(out, variants.len() as u32);
            for (vname, payload) in variants {
                put_var_u32(out, strings.intern(vname));
                match payload {
                    Some(p) => {
                        out.push(1);
                        encode_shape(p, strings, out);
                    }
                    None => out.push(0),
                }
            }
        }
    }
}

fn decode_shape(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    depth: usize,
) -> Result<ValueShape, String> {
    if depth > 128 {
        return Err("CEXE ValueShape nesting exceeds limit".into());
    }
    Ok(match read_u8(bytes, pos)? {
        1 => ValueShape::I64,
        2 => ValueShape::U64,
        3 => ValueShape::Narrow(match read_u8(bytes, pos)? {
            1 => NarrowInt::I8,
            2 => NarrowInt::U8,
            3 => NarrowInt::I16,
            4 => NarrowInt::U16,
            5 => NarrowInt::I32,
            6 => NarrowInt::U32,
            other => return Err(format!("invalid NarrowInt tag {other}")),
        }),
        4 => ValueShape::Wide(match read_u8(bytes, pos)? {
            1 => WideInt::I128,
            2 => WideInt::U128,
            other => return Err(format!("invalid WideInt tag {other}")),
        }),
        5 => ValueShape::Float(match read_u8(bytes, pos)? {
            1 => FloatKind::F32,
            2 => FloatKind::F64,
            other => return Err(format!("invalid FloatKind tag {other}")),
        }),
        6 => ValueShape::Bool,
        7 => ValueShape::Char,
        8 => ValueShape::Text,
        9 => ValueShape::HeapText,
        10 => ValueShape::Atom,
        11 => ValueShape::Vector(Box::new(decode_shape(bytes, pos, strings, depth + 1)?)),
        12 => ValueShape::Map(Box::new(decode_shape(bytes, pos, strings, depth + 1)?)),
        13 => ValueShape::Binary,
        14 => {
            let inner = decode_shape(bytes, pos, strings, depth + 1)?;
            let len = usize::try_from(get_var_u64(bytes, pos)?).map_err(|_| "Array len overflow")?;
            ValueShape::Array(Box::new(inner), len)
        }
        15 => ValueShape::Slice(Box::new(decode_shape(bytes, pos, strings, depth + 1)?)),
        16 => ValueShape::Option(Box::new(decode_shape(bytes, pos, strings, depth + 1)?)),
        17 => {
            let ok = decode_shape(bytes, pos, strings, depth + 1)?;
            let err = decode_shape(bytes, pos, strings, depth + 1)?;
            ValueShape::Result(Box::new(ok), Box::new(err))
        }
        18 => {
            let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
            let count = get_var_u32(bytes, pos)? as usize;
            if count > 65536 {
                return Err("CEXE Struct fields exceed limit".into());
            }
            let mut fields = Vec::with_capacity(count);
            for _ in 0..count {
                let fname = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let fshape = decode_shape(bytes, pos, strings, depth + 1)?;
                fields.push((fname, fshape));
            }
            ValueShape::Struct { name, fields }
        }
        19 => {
            let name = strings.get_owned(get_var_u32(bytes, pos)?)?;
            let count = get_var_u32(bytes, pos)? as usize;
            if count > 65536 {
                return Err("CEXE Enum variants exceed limit".into());
            }
            let mut variants = Vec::with_capacity(count);
            for _ in 0..count {
                let vname = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let payload = if read_u8(bytes, pos)? != 0 {
                    Some(decode_shape(bytes, pos, strings, depth + 1)?)
                } else {
                    None
                };
                variants.push((vname, payload));
            }
            ValueShape::Enum { name, variants }
        }
        other => return Err(format!("invalid CEXE ValueShape tag {other}")),
    })
}

fn encode_value(val: &Value, strings: &mut StringTableBuilder, out: &mut Vec<u8>) -> Result<(), String> {
    match val {
        Value::I64(n) => {
            out.push(1);
            put_zigzag_i64(out, *n);
        }
        Value::U64(n) => {
            out.push(2);
            put_var_u64(out, *n);
        }
        Value::Owned(_) => return Err("OwnedHandle cannot be serialized into static EXEC image".into()),
        Value::Wide(WideValue::I128(n)) => {
            out.push(3);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Wide(WideValue::U128(n)) => {
            out.push(4);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Float(FloatValue::F32(bits)) => {
            out.push(5);
            out.extend_from_slice(&bits.to_le_bytes());
        }
        Value::Float(FloatValue::F64(bits)) => {
            out.push(6);
            out.extend_from_slice(&bits.to_le_bytes());
        }
        Value::Bool(b) => out.push(if *b { 8 } else { 7 }),
        Value::Char(c) => {
            out.push(9);
            put_var_u32(out, *c as u32);
        }
        Value::Text(s) => {
            out.push(10);
            put_var_u32(out, strings.intern(s));
        }
        Value::Atom(id) => {
            out.push(11);
            put_var_u32(out, strings.intern(id.as_str()));
        }
        Value::Array(items) => {
            out.push(12);
            put_var_u32(out, items.len() as u32);
            for v in items {
                encode_value(v, strings, out)?;
            }
        }
        Value::Slice(items) => {
            out.push(13);
            put_var_u32(out, items.len() as u32);
            for v in items {
                encode_value(v, strings, out)?;
            }
        }
        Value::Vector { elements, capacity } => {
            out.push(14);
            put_var_u32(out, elements.len() as u32);
            put_var_u32(out, (*capacity).max(elements.len()) as u32);
            for v in elements.as_slice() {
                encode_value(v, strings, out)?;
            }
        }
        Value::Map(map) => {
            out.push(15);
            put_var_u32(out, map.len() as u32);
            for (k, v) in map.iter() {
                encode_value(k, strings, out)?;
                encode_value(v, strings, out)?;
            }
        }
        Value::Bytes(bytes) => {
            out.push(16);
            let s = bytes.as_slice();
            put_var_u32(out, s.len() as u32);
            out.extend_from_slice(s);
        }
        Value::None => out.push(17),
        Value::Some(inner) => {
            out.push(18);
            encode_value(inner, strings, out)?;
        }
        Value::Ok(inner) => {
            out.push(19);
            encode_value(inner, strings, out)?;
        }
        Value::Err(inner) => {
            out.push(20);
            encode_value(inner, strings, out)?;
        }
        Value::Record(fields) => {
            out.push(21);
            put_var_u32(out, fields.len() as u32);
            for v in fields {
                encode_value(v, strings, out)?;
            }
        }
        Value::Variant { tag, payload } => {
            out.push(22);
            put_var_u32(out, *tag);
            match payload {
                Some(p) => {
                    out.push(1);
                    encode_value(p, strings, out)?;
                }
                None => out.push(0),
            }
        }
    }
    Ok(())
}

fn decode_value(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    depth: usize,
) -> Result<Value, String> {
    if depth > 128 {
        return Err("CEXE Value nesting exceeds limit".into());
    }
    Ok(match read_u8(bytes, pos)? {
        1 => Value::I64(get_zigzag_i64(bytes, pos)?),
        2 => Value::U64(get_var_u64(bytes, pos)?),
        3 => {
            let end = pos.checked_add(16).ok_or("i128 overflow")?;
            let b = bytes.get(*pos..end).ok_or("unexpected EOF in i128")?;
            *pos = end;
            Value::Wide(WideValue::I128(i128::from_le_bytes(b.try_into().unwrap())))
        }
        4 => {
            let end = pos.checked_add(16).ok_or("u128 overflow")?;
            let b = bytes.get(*pos..end).ok_or("unexpected EOF in u128")?;
            *pos = end;
            Value::Wide(WideValue::U128(u128::from_le_bytes(b.try_into().unwrap())))
        }
        5 => {
            let end = pos.checked_add(4).ok_or("f32 overflow")?;
            let b = bytes.get(*pos..end).ok_or("unexpected EOF in f32")?;
            *pos = end;
            Value::Float(FloatValue::F32(u32::from_le_bytes(b.try_into().unwrap())))
        }
        6 => {
            let end = pos.checked_add(8).ok_or("f64 overflow")?;
            let b = bytes.get(*pos..end).ok_or("unexpected EOF in f64")?;
            *pos = end;
            Value::Float(FloatValue::F64(u64::from_le_bytes(b.try_into().unwrap())))
        }
        7 => Value::Bool(false),
        8 => Value::Bool(true),
        9 => {
            let c = char::from_u32(get_var_u32(bytes, pos)?).ok_or("invalid char in CEXE")?;
            Value::Char(c)
        }
        10 => Value::Text(strings.get_owned(get_var_u32(bytes, pos)?)?),
        11 => {
            let s = strings.get(get_var_u32(bytes, pos)?)?;
            Value::Atom(AtomId::try_intern(s).map_err(|e| e.to_string())?)
        }
        12 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_WIRE_ITEMS {
                return Err("CEXE Array exceeds limit".into());
            }
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(decode_value(bytes, pos, strings, depth + 1)?);
            }
            Value::Array(items)
        }
        13 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_WIRE_ITEMS {
                return Err("CEXE Slice exceeds limit".into());
            }
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(decode_value(bytes, pos, strings, depth + 1)?);
            }
            Value::Slice(items)
        }
        14 => {
            let n = get_var_u32(bytes, pos)? as usize;
            let cap = (get_var_u32(bytes, pos)? as usize).max(n);
            if n > MAX_WIRE_ITEMS {
                return Err("CEXE Vector exceeds limit".into());
            }
            let mut items = Vec::with_capacity(cap.min(MAX_WIRE_ITEMS));
            for _ in 0..n {
                items.push(decode_value(bytes, pos, strings, depth + 1)?);
            }
            Value::Vector {
                elements: SharedVec::from_vec(items),
                capacity: cap,
            }
        }
        15 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_WIRE_ITEMS {
                return Err("CEXE Map exceeds limit".into());
            }
            let mut map = OrderedMap::default();
            for _ in 0..n {
                let k = decode_value(bytes, pos, strings, depth + 1)?;
                let v = decode_value(bytes, pos, strings, depth + 1)?;
                map.put(k, v);
            }
            Value::Map(map)
        }
        16 => {
            let len = get_var_u32(bytes, pos)? as usize;
            let end = pos.checked_add(len).ok_or("Bytes len overflow")?;
            let slice = bytes.get(*pos..end).ok_or("unexpected EOF in Bytes")?;
            *pos = end;
            Value::Bytes(SharedBytes::from(slice))
        }
        17 => Value::None,
        18 => Value::Some(Box::new(decode_value(bytes, pos, strings, depth + 1)?)),
        19 => Value::Ok(Box::new(decode_value(bytes, pos, strings, depth + 1)?)),
        20 => Value::Err(Box::new(decode_value(bytes, pos, strings, depth + 1)?)),
        21 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > 65536 {
                return Err("CEXE Record exceeds limit".into());
            }
            let mut fields = Vec::with_capacity(n);
            for _ in 0..n {
                fields.push(decode_value(bytes, pos, strings, depth + 1)?);
            }
            Value::Record(fields)
        }
        22 => {
            let tag = get_var_u32(bytes, pos)?;
            let payload = if read_u8(bytes, pos)? != 0 {
                Some(Box::new(decode_value(bytes, pos, strings, depth + 1)?))
            } else {
                None
            };
            Value::Variant { tag, payload }
        }
        other => return Err(format!("invalid CEXE Value tag {other}")),
    })
}

fn encode_variant(v: &SumVariant, out: &mut Vec<u8>) {
    match v {
        SumVariant::None => out.push(1),
        SumVariant::Some => out.push(2),
        SumVariant::Ok => out.push(3),
        SumVariant::Err => out.push(4),
        SumVariant::Named(tag) => {
            out.push(5);
            put_var_u32(out, *tag);
        }
    }
}

fn decode_variant(bytes: &[u8], pos: &mut usize) -> Result<SumVariant, String> {
    Ok(match read_u8(bytes, pos)? {
        1 => SumVariant::None,
        2 => SumVariant::Some,
        3 => SumVariant::Ok,
        4 => SumVariant::Err,
        5 => SumVariant::Named(get_var_u32(bytes, pos)?),
        other => return Err(format!("invalid SumVariant tag {other}")),
    })
}

fn encode_reg(r: Reg, out: &mut Vec<u8>) {
    put_var_u32(out, r.0 as u32);
}

fn decode_reg(bytes: &[u8], pos: &mut usize) -> Result<Reg, String> {
    Ok(Reg(get_var_u32(bytes, pos)? as usize))
}

fn encode_reg_vec(regs: &[Reg], out: &mut Vec<u8>) {
    put_var_u32(out, regs.len() as u32);
    for &r in regs {
        encode_reg(r, out);
    }
}

fn decode_reg_vec(bytes: &[u8], pos: &mut usize) -> Result<Vec<Reg>, String> {
    let n = get_var_u32(bytes, pos)? as usize;
    if n > MAX_WIRE_ITEMS {
        return Err("CEXE register list exceeds limit".into());
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(decode_reg(bytes, pos)?);
    }
    Ok(out)
}

fn encode_op(op: &Op, strings: &mut StringTableBuilder, out: &mut Vec<u8>) -> Result<(), String> {
    match op {
        Op::Const { dest, value } => {
            out.push(1);
            encode_reg(*dest, out);
            encode_value(value, strings, out)?;
        }
        Op::Array { dest, elements } => {
            out.push(2);
            encode_reg(*dest, out);
            encode_reg_vec(elements, out);
        }
        Op::Index { dest, source, index } => {
            out.push(3);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*index, out);
        }
        Op::WithIndex { dest, source, index, value } => {
            out.push(4);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*index, out);
            encode_reg(*value, out);
        }
        Op::Slice { dest, source, start, end } => {
            out.push(5);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*start, out);
            encode_reg(*end, out);
        }
        Op::Len { dest, source } => {
            out.push(6);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::TextConcat { dest, left, right } => {
            out.push(7);
            encode_reg(*dest, out);
            encode_reg(*left, out);
            encode_reg(*right, out);
        }
        Op::TextClone { dest, source } => {
            out.push(8);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::TextSplice { dest, source, start, end, replacement } => {
            out.push(9);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*start, out);
            encode_reg(*end, out);
            encode_reg(*replacement, out);
        }
        Op::TextTruncate { dest, source, length } => {
            out.push(10);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*length, out);
        }
        Op::TextQuery { dest, source, needle, query } => {
            out.push(11);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*needle, out);
            out.push(match query {
                TextQuery::Contains => 1,
                TextQuery::StartsWith => 2,
                TextQuery::EndsWith => 3,
                TextQuery::Find => 4,
            });
        }
        Op::Clone { dest, source } => {
            out.push(12);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::MapNew { dest } => {
            out.push(13);
            encode_reg(*dest, out);
        }
        Op::MapPut { dest, source, key, value } => {
            out.push(14);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*key, out);
            encode_reg(*value, out);
        }
        Op::MapGet { dest, source, key } => {
            out.push(15);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*key, out);
        }
        Op::MapRemove { dest, updated, source, key } => {
            out.push(16);
            encode_reg(*dest, out);
            encode_reg(*updated, out);
            encode_reg(*source, out);
            encode_reg(*key, out);
        }
        Op::BinaryNew { dest } => {
            out.push(17);
            encode_reg(*dest, out);
        }
        Op::BinaryPush { dest, source, value } => {
            out.push(18);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*value, out);
        }
        Op::BinaryConcat { dest, left, right } => {
            out.push(19);
            encode_reg(*dest, out);
            encode_reg(*left, out);
            encode_reg(*right, out);
        }
        Op::VecNew { dest, capacity } => {
            out.push(20);
            encode_reg(*dest, out);
            encode_reg(*capacity, out);
        }
        Op::VecFrom { dest, source } => {
            out.push(21);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::VecPush { dest, source, value } => {
            out.push(22);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*value, out);
        }
        Op::VecInsert { dest, source, index, value } => {
            out.push(23);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*index, out);
            encode_reg(*value, out);
        }
        Op::VecReserve { dest, source, additional } => {
            out.push(24);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*additional, out);
        }
        Op::VecClear { dest, source } => {
            out.push(25);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::VecClone { dest, source } => {
            out.push(26);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::VecExtend { dest, source, other } => {
            out.push(27);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*other, out);
        }
        Op::VecTruncate { dest, source, length } => {
            out.push(28);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*length, out);
        }
        Op::VecReverse { dest, source } => {
            out.push(29);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::VecSwap { dest, source, left, right } => {
            out.push(30);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_reg(*left, out);
            encode_reg(*right, out);
        }
        Op::VecPop { dest, updated, source } => {
            out.push(31);
            encode_reg(*dest, out);
            encode_reg(*updated, out);
            encode_reg(*source, out);
        }
        Op::VecRemove { dest, updated, source, index } => {
            out.push(32);
            encode_reg(*dest, out);
            encode_reg(*updated, out);
            encode_reg(*source, out);
            encode_reg(*index, out);
        }
        Op::Capacity { dest, source } => {
            out.push(33);
            encode_reg(*dest, out);
            encode_reg(*source, out);
        }
        Op::Record { dest, fields } => {
            out.push(34);
            encode_reg(*dest, out);
            encode_reg_vec(fields, out);
        }
        Op::Field { dest, source, index } => {
            out.push(35);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            put_var_u32(out, *index as u32);
        }
        Op::WithField { dest, source, index, value } => {
            out.push(36);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            put_var_u32(out, *index as u32);
            encode_reg(*value, out);
        }
        Op::Make { dest, variant, payload } => {
            out.push(37);
            encode_reg(*dest, out);
            encode_variant(variant, out);
            match payload {
                Some(r) => {
                    out.push(1);
                    encode_reg(*r, out);
                }
                None => out.push(0),
            }
        }
        Op::Test { dest, source, variant } => {
            out.push(38);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_variant(variant, out);
        }
        Op::Extract { dest, source, variant } => {
            out.push(39);
            encode_reg(*dest, out);
            encode_reg(*source, out);
            encode_variant(variant, out);
        }
        Op::Equal { dest, left, right } => {
            out.push(40);
            encode_reg(*dest, out);
            encode_reg(*left, out);
            encode_reg(*right, out);
        }
        Op::Binary { dest, op, left, right } => {
            out.push(41);
            encode_reg(*dest, out);
            out.push(match op {
                Binary::Add => 1,
                Binary::Subtract => 2,
                Binary::Multiply => 3,
                Binary::Divide => 4,
                Binary::Remainder => 5,
                Binary::Bits(Bitwise::And) => 6,
                Binary::Bits(Bitwise::Xor) => 7,
                Binary::Bits(Bitwise::Or) => 8,
                Binary::Bits(Bitwise::Left) => 9,
                Binary::Bits(Bitwise::Right) => 10,
                Binary::Less => 11,
                Binary::LessEqual => 12,
                Binary::Greater => 13,
                Binary::GreaterEqual => 14,
                Binary::NotEqual => 15,
            });
            encode_reg(*left, out);
            encode_reg(*right, out);
        }
        Op::Unary { dest, op, value } => {
            out.push(42);
            encode_reg(*dest, out);
            out.push(match op {
                Unary::Neg => 1,
                Unary::Not => 2,
                Unary::BitNot => 3,
                Unary::IntCast => 4,
                Unary::ToU64Bits => 5,
            });
            encode_reg(*value, out);
        }
        Op::Call { dest, name, args } => {
            out.push(43);
            encode_reg(*dest, out);
            put_var_u32(out, strings.intern(name));
            encode_reg_vec(args, out);
        }
        Op::CallUnit { name, args } => {
            out.push(44);
            put_var_u32(out, strings.intern(name));
            encode_reg_vec(args, out);
        }
        Op::Phi { dest, sources } => {
            out.push(45);
            encode_reg(*dest, out);
            put_var_u32(out, sources.len() as u32);
            for (blk, reg) in sources {
                put_var_u32(out, blk.0 as u32);
                encode_reg(*reg, out);
            }
        }
    }
    Ok(())
}

fn decode_op(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
    table_renames: &HashMap<String, String>,
) -> Result<Op, String> {
    Ok(match read_u8(bytes, pos)? {
        1 => Op::Const {
            dest: decode_reg(bytes, pos)?,
            value: decode_value(bytes, pos, strings, 0)?,
        },
        2 => Op::Array {
            dest: decode_reg(bytes, pos)?,
            elements: decode_reg_vec(bytes, pos)?,
        },
        3 => Op::Index {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            index: decode_reg(bytes, pos)?,
        },
        4 => Op::WithIndex {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            index: decode_reg(bytes, pos)?,
            value: decode_reg(bytes, pos)?,
        },
        5 => Op::Slice {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            start: decode_reg(bytes, pos)?,
            end: decode_reg(bytes, pos)?,
        },
        6 => Op::Len {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        7 => Op::TextConcat {
            dest: decode_reg(bytes, pos)?,
            left: decode_reg(bytes, pos)?,
            right: decode_reg(bytes, pos)?,
        },
        8 => Op::TextClone {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        9 => Op::TextSplice {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            start: decode_reg(bytes, pos)?,
            end: decode_reg(bytes, pos)?,
            replacement: decode_reg(bytes, pos)?,
        },
        10 => Op::TextTruncate {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            length: decode_reg(bytes, pos)?,
        },
        11 => Op::TextQuery {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            needle: decode_reg(bytes, pos)?,
            query: match read_u8(bytes, pos)? {
                1 => TextQuery::Contains,
                2 => TextQuery::StartsWith,
                3 => TextQuery::EndsWith,
                4 => TextQuery::Find,
                other => return Err(format!("invalid TextQuery tag {other}")),
            },
        },
        12 => Op::Clone {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        13 => Op::MapNew { dest: decode_reg(bytes, pos)? },
        14 => Op::MapPut {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            key: decode_reg(bytes, pos)?,
            value: decode_reg(bytes, pos)?,
        },
        15 => Op::MapGet {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            key: decode_reg(bytes, pos)?,
        },
        16 => Op::MapRemove {
            dest: decode_reg(bytes, pos)?,
            updated: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            key: decode_reg(bytes, pos)?,
        },
        17 => Op::BinaryNew { dest: decode_reg(bytes, pos)? },
        18 => Op::BinaryPush {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            value: decode_reg(bytes, pos)?,
        },
        19 => Op::BinaryConcat {
            dest: decode_reg(bytes, pos)?,
            left: decode_reg(bytes, pos)?,
            right: decode_reg(bytes, pos)?,
        },
        20 => Op::VecNew {
            dest: decode_reg(bytes, pos)?,
            capacity: decode_reg(bytes, pos)?,
        },
        21 => Op::VecFrom {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        22 => Op::VecPush {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            value: decode_reg(bytes, pos)?,
        },
        23 => Op::VecInsert {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            index: decode_reg(bytes, pos)?,
            value: decode_reg(bytes, pos)?,
        },
        24 => Op::VecReserve {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            additional: decode_reg(bytes, pos)?,
        },
        25 => Op::VecClear {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        26 => Op::VecClone {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        27 => Op::VecExtend {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            other: decode_reg(bytes, pos)?,
        },
        28 => Op::VecTruncate {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            length: decode_reg(bytes, pos)?,
        },
        29 => Op::VecReverse {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        30 => Op::VecSwap {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            left: decode_reg(bytes, pos)?,
            right: decode_reg(bytes, pos)?,
        },
        31 => Op::VecPop {
            dest: decode_reg(bytes, pos)?,
            updated: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        32 => Op::VecRemove {
            dest: decode_reg(bytes, pos)?,
            updated: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            index: decode_reg(bytes, pos)?,
        },
        33 => Op::Capacity {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
        },
        34 => Op::Record {
            dest: decode_reg(bytes, pos)?,
            fields: decode_reg_vec(bytes, pos)?,
        },
        35 => Op::Field {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            index: get_var_u32(bytes, pos)? as usize,
        },
        36 => Op::WithField {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            index: get_var_u32(bytes, pos)? as usize,
            value: decode_reg(bytes, pos)?,
        },
        37 => Op::Make {
            dest: decode_reg(bytes, pos)?,
            variant: decode_variant(bytes, pos)?,
            payload: if read_u8(bytes, pos)? != 0 {
                Some(decode_reg(bytes, pos)?)
            } else {
                None
            },
        },
        38 => Op::Test {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            variant: decode_variant(bytes, pos)?,
        },
        39 => Op::Extract {
            dest: decode_reg(bytes, pos)?,
            source: decode_reg(bytes, pos)?,
            variant: decode_variant(bytes, pos)?,
        },
        40 => Op::Equal {
            dest: decode_reg(bytes, pos)?,
            left: decode_reg(bytes, pos)?,
            right: decode_reg(bytes, pos)?,
        },
        41 => {
            let dest = decode_reg(bytes, pos)?;
            let op = match read_u8(bytes, pos)? {
                1 => Binary::Add,
                2 => Binary::Subtract,
                3 => Binary::Multiply,
                4 => Binary::Divide,
                5 => Binary::Remainder,
                6 => Binary::Bits(Bitwise::And),
                7 => Binary::Bits(Bitwise::Xor),
                8 => Binary::Bits(Bitwise::Or),
                9 => Binary::Bits(Bitwise::Left),
                10 => Binary::Bits(Bitwise::Right),
                11 => Binary::Less,
                12 => Binary::LessEqual,
                13 => Binary::Greater,
                14 => Binary::GreaterEqual,
                15 => Binary::NotEqual,
                other => return Err(format!("invalid Binary tag {other}")),
            };
            let left = decode_reg(bytes, pos)?;
            let right = decode_reg(bytes, pos)?;
            Op::Binary { dest, op, left, right }
        }
        42 => {
            let dest = decode_reg(bytes, pos)?;
            let op = match read_u8(bytes, pos)? {
                1 => Unary::Neg,
                2 => Unary::Not,
                3 => Unary::BitNot,
                4 => Unary::IntCast,
                5 => Unary::ToU64Bits,
                other => return Err(format!("invalid Unary tag {other}")),
            };
            let value = decode_reg(bytes, pos)?;
            Op::Unary { dest, op, value }
        }
        43 => {
            let dest = decode_reg(bytes, pos)?;
            let raw_name = strings.get(get_var_u32(bytes, pos)?)?;
            let name = table_renames
                .get(raw_name)
                .cloned()
                .unwrap_or_else(|| raw_name.to_owned());
            let args = decode_reg_vec(bytes, pos)?;
            Op::Call { dest, name, args }
        }
        44 => {
            let raw_name = strings.get(get_var_u32(bytes, pos)?)?;
            let name = table_renames
                .get(raw_name)
                .cloned()
                .unwrap_or_else(|| raw_name.to_owned());
            let args = decode_reg_vec(bytes, pos)?;
            Op::CallUnit { name, args }
        }
        45 => {
            let dest = decode_reg(bytes, pos)?;
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_WIRE_ITEMS {
                return Err("CEXE Phi sources exceed limit".into());
            }
            let mut sources = Vec::with_capacity(n);
            for _ in 0..n {
                let blk = Block(get_var_u32(bytes, pos)? as usize);
                let reg = decode_reg(bytes, pos)?;
                sources.push((blk, reg));
            }
            Op::Phi { dest, sources }
        }
        other => return Err(format!("invalid CEXE Op tag {other}")),
    })
}

fn encode_exit(exit: &Option<Exit>, out: &mut Vec<u8>) {
    match exit {
        None => out.push(0),
        Some(Exit::Return(r)) => {
            out.push(1);
            encode_reg(*r, out);
        }
        Some(Exit::ReturnUnit) => out.push(2),
        Some(Exit::ReturnCaptured { reply, values }) => {
            out.push(3);
            match reply {
                Some(r) => {
                    out.push(1);
                    encode_reg(*r, out);
                }
                None => out.push(0),
            }
            encode_reg_vec(values, out);
        }
        Some(Exit::Jump(b)) => {
            out.push(4);
            put_var_u32(out, b.0 as u32);
        }
        Some(Exit::Branch { condition, yes, no }) => {
            out.push(5);
            encode_reg(*condition, out);
            put_var_u32(out, yes.0 as u32);
            put_var_u32(out, no.0 as u32);
        }
        Some(Exit::Trap) => out.push(6),
    }
}

fn decode_exit(bytes: &[u8], pos: &mut usize) -> Result<Option<Exit>, String> {
    Ok(match read_u8(bytes, pos)? {
        0 => None,
        1 => Some(Exit::Return(decode_reg(bytes, pos)?)),
        2 => Some(Exit::ReturnUnit),
        3 => {
            let reply = if read_u8(bytes, pos)? != 0 {
                Some(decode_reg(bytes, pos)?)
            } else {
                None
            };
            let values = decode_reg_vec(bytes, pos)?;
            Some(Exit::ReturnCaptured { reply, values })
        }
        4 => Some(Exit::Jump(Block(get_var_u32(bytes, pos)? as usize))),
        5 => Some(Exit::Branch {
            condition: decode_reg(bytes, pos)?,
            yes: Block(get_var_u32(bytes, pos)? as usize),
            no: Block(get_var_u32(bytes, pos)? as usize),
        }),
        6 => Some(Exit::Trap),
        other => return Err(format!("invalid CEXE Exit tag {other}")),
    })
}

fn encode_const_table(
    table: &ConstTable,
    strings: &mut StringTableBuilder,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    encode_shape(&table.key_shape, strings, out);
    encode_shape(&table.result_shape, strings, out);
    match &table.default {
        Some(v) => {
            out.push(1);
            encode_value(v, strings, out)?;
        }
        None => out.push(0),
    }
    match &table.storage {
        Storage::Dense { min, entries } => {
            out.push(1);
            out.extend_from_slice(&min.to_le_bytes());
            put_var_u32(out, entries.len() as u32);
            for opt in entries {
                match opt {
                    Some(v) => {
                        out.push(1);
                        encode_value(v, strings, out)?;
                    }
                    None => out.push(0),
                }
            }
        }
        Storage::SparseInt(map) => {
            out.push(2);
            put_var_u32(out, map.len() as u32);
            let mut items: Vec<(&i128, &Value)> = map.iter().collect();
            items.sort_unstable_by_key(|(k, _)| **k);
            for (k, v) in items {
                out.extend_from_slice(&k.to_le_bytes());
                encode_value(v, strings, out)?;
            }
        }
        Storage::Atoms(map) => {
            out.push(3);
            put_var_u32(out, map.len() as u32);
            let mut items: Vec<(&str, &Value)> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            items.sort_unstable_by_key(|(k, _)| *k);
            for (k, v) in items {
                put_var_u32(out, strings.intern(k));
                encode_value(v, strings, out)?;
            }
        }
    }
    Ok(())
}

fn decode_const_table(
    bytes: &[u8],
    pos: &mut usize,
    strings: &StringTableView<'_>,
) -> Result<ConstTable, String> {
    let key_shape = decode_shape(bytes, pos, strings, 0)?;
    let result_shape = decode_shape(bytes, pos, strings, 0)?;
    let default = if read_u8(bytes, pos)? != 0 {
        Some(decode_value(bytes, pos, strings, 0)?)
    } else {
        None
    };
    match read_u8(bytes, pos)? {
        1 => {
            let end = pos.checked_add(16).ok_or("Dense min overflow")?;
            let min_b = bytes.get(*pos..end).ok_or("unexpected EOF in Dense min")?;
            *pos = end;
            let min = i128::from_le_bytes(min_b.try_into().unwrap());
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_WIRE_ITEMS {
                return Err("ConstTable Dense entries exceed limit".into());
            }
            let mut entries = Vec::with_capacity(n);
            for (idx, _) in (0..n).enumerate() {
                if read_u8(bytes, pos)? != 0 {
                    let v = decode_value(bytes, pos, strings, 0)?;
                    entries.push((min + (idx as i128), v));
                }
            }
            Ok(ConstTable::from_int_entries(key_shape, result_shape, entries, default))
        }
        2 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_WIRE_ITEMS {
                return Err("ConstTable SparseInt entries exceed limit".into());
            }
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                let end = pos.checked_add(16).ok_or("SparseInt key overflow")?;
                let kb = bytes.get(*pos..end).ok_or("unexpected EOF in SparseInt key")?;
                *pos = end;
                let k = i128::from_le_bytes(kb.try_into().unwrap());
                let v = decode_value(bytes, pos, strings, 0)?;
                entries.push((k, v));
            }
            Ok(ConstTable::from_int_entries(key_shape, result_shape, entries, default))
        }
        3 => {
            let n = get_var_u32(bytes, pos)? as usize;
            if n > MAX_WIRE_ITEMS {
                return Err("ConstTable Atom entries exceed limit".into());
            }
            let mut entries = Vec::with_capacity(n);
            for _ in 0..n {
                let k = strings.get_owned(get_var_u32(bytes, pos)?)?;
                let v = decode_value(bytes, pos, strings, 0)?;
                entries.push((k, v));
            }
            ConstTable::try_from_atom_entries(result_shape, entries, default)
                .map_err(|e| e.to_string())
        }
        other => Err(format!("invalid ConstTable storage tag {other}")),
    }
}

/// Encode pre-lowered synchronous `Vec<nested::Function>` into a compact `CEXE` binary image.
pub fn encode_sync_functions(functions: &[Function], include_locations: bool) -> Result<Vec<u8>, String> {
    let mut strings = StringTableBuilder::new();
    let mut body = Vec::new();
    put_var_u32(&mut body, functions.len() as u32);
    for f in functions {
        put_var_u32(&mut body, strings.intern(&f.name));
        // Const tables first so decoder can map fresh registry names before decoding ops
        put_var_u32(&mut body, f.const_tables.len() as u32);
        for (sym, table) in &f.const_tables {
            put_var_u32(&mut body, strings.intern(sym));
            encode_const_table(table, &mut strings, &mut body)?;
        }
        put_var_u32(&mut body, f.signature.parameters.len() as u32);
        for p in &f.signature.parameters {
            encode_shape(p, &mut strings, &mut body);
        }
        match &f.signature.result {
            Some(r) => {
                body.push(1);
                encode_shape(r, &mut strings, &mut body);
            }
            None => body.push(0),
        }
        encode_reg_vec(&f.parameters, &mut body);
        put_var_u32(&mut body, f.borrowed_params.len() as u32);
        for &b in &f.borrowed_params {
            body.push(u8::from(b));
        }
        put_var_u32(&mut body, f.kinds.len() as u32);
        for k in &f.kinds {
            encode_shape(k, &mut strings, &mut body);
        }
        put_var_u32(&mut body, f.captures.len() as u32);
        for c in &f.captures {
            encode_shape(c, &mut strings, &mut body);
        }
        body.push(u8::from(f.recoverable));
        match &f.file {
            Some(file) if include_locations => {
                body.push(1);
                put_var_u32(&mut body, strings.intern(file));
            }
            _ => body.push(0),
        }
        put_var_u32(&mut body, f.blocks.len() as u32);
        for b in &f.blocks {
            put_var_u32(&mut body, b.operations.len() as u32);
            for op in &b.operations {
                encode_op(op, &mut strings, &mut body)?;
            }
            encode_exit(&b.exit, &mut body);
            match b.fault_target {
                Some(ft) => {
                    body.push(1);
                    put_var_u32(&mut body, ft.0 as u32);
                }
                None => body.push(0),
            }
        }
        if include_locations && !f.locations.is_empty() {
            body.push(1);
            put_var_u32(&mut body, f.locations.len() as u32);
            let mut prev_line = 0i64;
            for blk_locs in &f.locations {
                put_var_u32(&mut body, blk_locs.len() as u32);
                for loc in blk_locs {
                    match loc {
                        Some(l) => {
                            body.push(1);
                            let line = i64::from(l.line);
                            put_zigzag_i64(&mut body, line - prev_line);
                            prev_line = line;
                            put_var_u32(&mut body, l.column);
                        }
                        None => body.push(0),
                    }
                }
            }
        } else {
            body.push(0);
        }
    }

    let strt = strings.finish();
    let mut out = Vec::with_capacity(16 + strt.len() + body.len());
    out.extend_from_slice(CEXE_MAGIC);
    out.extend_from_slice(&CEXE_WIRE_ABI.to_le_bytes());
    put_var_u32(&mut out, strt.len() as u32);
    put_var_u32(&mut out, body.len() as u32);
    out.extend_from_slice(&strt);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decode a `CEXE` pre-lowered synchronous MIR image in a single linear pass.
pub fn decode_sync_functions(raw: &[u8]) -> Result<Vec<Function>, String> {
    if raw.len() < 10 || &raw[..4] != CEXE_MAGIC {
        return Err("invalid CEXE pre-lowered MIR header".into());
    }
    let abi = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    if abi != CEXE_WIRE_ABI {
        return Err(format!(
            "incompatible CEXE wire ABI 0x{abi:08x} (expected 0x{CEXE_WIRE_ABI:08x}, format v{CEXE_FORMAT_VERSION})"
        ));
    }
    let mut pos = 8usize;
    let strt_len = get_var_u32(raw, &mut pos)? as usize;
    let body_len = get_var_u32(raw, &mut pos)? as usize;
    let body_off = pos.checked_add(strt_len).ok_or("CEXE offset overflow")?;
    let end_off = body_off.checked_add(body_len).ok_or("CEXE offset overflow")?;
    if end_off != raw.len() {
        return Err("CEXE section size mismatch".into());
    }
    let strings = StringTableView::decode(&raw[pos..body_off])?;
    let body = &raw[body_off..end_off];
    let mut bpos = 0usize;
    let fn_count = get_var_u32(body, &mut bpos)? as usize;
    if fn_count > MAX_WIRE_ITEMS {
        return Err("CEXE function count exceeds limit".into());
    }
    let mut functions = Vec::with_capacity(fn_count);
    for _ in 0..fn_count {
        let name = strings.get_owned(get_var_u32(body, &mut bpos)?)?;
        let ct_count = get_var_u32(body, &mut bpos)? as usize;
        if ct_count > 65536 {
            return Err("CEXE const_tables count exceeds limit".into());
        }
        let mut const_tables = Vec::with_capacity(ct_count);
        let mut table_renames: HashMap<String, String> = HashMap::new();
        for _ in 0..ct_count {
            let old_sym = strings.get_owned(get_var_u32(body, &mut bpos)?)?;
            let decoded_table = decode_const_table(body, &mut bpos, &strings)?;
            let (new_sym, arc_table): (String, Arc<ConstTable>) = const_table::register(decoded_table);
            table_renames.insert(old_sym, new_sym.clone());
            const_tables.push((new_sym, arc_table));
        }
        let param_n = get_var_u32(body, &mut bpos)? as usize;
        if param_n > 65536 {
            return Err("CEXE parameter count exceeds limit".into());
        }
        let mut sig_params = Vec::with_capacity(param_n);
        for _ in 0..param_n {
            sig_params.push(decode_shape(body, &mut bpos, &strings, 0)?);
        }
        let result = if read_u8(body, &mut bpos)? != 0 {
            Some(decode_shape(body, &mut bpos, &strings, 0)?)
        } else {
            None
        };
        let parameters = decode_reg_vec(body, &mut bpos)?;
        let bp_n = get_var_u32(body, &mut bpos)? as usize;
        if bp_n > 65536 {
            return Err("CEXE borrowed_params count exceeds limit".into());
        }
        let mut borrowed_params = Vec::with_capacity(bp_n);
        for _ in 0..bp_n {
            borrowed_params.push(read_u8(body, &mut bpos)? != 0);
        }
        let kinds_n = get_var_u32(body, &mut bpos)? as usize;
        if kinds_n > MAX_WIRE_ITEMS {
            return Err("CEXE kinds count exceeds limit".into());
        }
        let mut kinds = Vec::with_capacity(kinds_n);
        for _ in 0..kinds_n {
            kinds.push(decode_shape(body, &mut bpos, &strings, 0)?);
        }
        let cap_n = get_var_u32(body, &mut bpos)? as usize;
        if cap_n > 65536 {
            return Err("CEXE captures count exceeds limit".into());
        }
        let mut captures = Vec::with_capacity(cap_n);
        for _ in 0..cap_n {
            captures.push(decode_shape(body, &mut bpos, &strings, 0)?);
        }
        let recoverable = read_u8(body, &mut bpos)? != 0;
        let file = if read_u8(body, &mut bpos)? != 0 {
            Some(strings.get_owned(get_var_u32(body, &mut bpos)?)?)
        } else {
            None
        };
        let blk_n = get_var_u32(body, &mut bpos)? as usize;
        if blk_n > MAX_WIRE_ITEMS {
            return Err("CEXE block count exceeds limit".into());
        }
        let mut blocks = Vec::with_capacity(blk_n);
        for _ in 0..blk_n {
            let op_n = get_var_u32(body, &mut bpos)? as usize;
            if op_n > MAX_WIRE_ITEMS {
                return Err("CEXE block operations exceed limit".into());
            }
            let mut operations = Vec::with_capacity(op_n);
            for _ in 0..op_n {
                operations.push(decode_op(body, &mut bpos, &strings, &table_renames)?);
            }
            let exit = decode_exit(body, &mut bpos)?;
            let fault_target = if read_u8(body, &mut bpos)? != 0 {
                Some(Block(get_var_u32(body, &mut bpos)? as usize))
            } else {
                None
            };
            blocks.push(BasicBlock { operations, exit, fault_target });
        }
        let locations = if read_u8(body, &mut bpos)? != 0 {
            let loc_blk_n = get_var_u32(body, &mut bpos)? as usize;
            let mut locs = Vec::with_capacity(loc_blk_n.min(MAX_WIRE_ITEMS));
            let mut prev_line = 0i64;
            for _ in 0..loc_blk_n {
                let n = get_var_u32(body, &mut bpos)? as usize;
                let mut row = Vec::with_capacity(n.min(MAX_WIRE_ITEMS));
                for _ in 0..n {
                    if read_u8(body, &mut bpos)? != 0 {
                        let line_i64 = prev_line + get_zigzag_i64(body, &mut bpos)?;
                        prev_line = line_i64;
                        let line = u32::try_from(line_i64).map_err(|_| "negative line in CEXE")?;
                        let column = get_var_u32(body, &mut bpos)?;
                        row.push(Some(SourceLoc { line, column, start: 0, end: 0 }));
                    } else {
                        row.push(None);
                    }
                }
                locs.push(row);
            }
            locs
        } else {
            Vec::new()
        };
        functions.push(Function {
            name,
            signature: Signature { parameters: sig_params, result },
            parameters,
            kinds,
            blocks,
            captures,
            recoverable,
            file,
            locations,
            const_tables,
            borrowed_params,
        });
    }
    if bpos != body.len() {
        return Err("trailing bytes in CEXE body".into());
    }
    Ok(functions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_cexe_sync_mir_with_atoms_records_and_maps() {
        let src = "\
struct Pair { tag: atom, count: i64 }
helper(n: i64): Pair -> Pair { tag: 'ready', count: n * 3 }.
main(): i64 ->
    p = helper(14),
    m = #{'ready' => p.count, 'idle' => 0},
    case p.tag of
        'ready' ->
            case map_get(m, 'ready') of
                Some(v) -> v;
                None -> 0
            end;
        _ -> -1
    end.
";
        let ast = celc_parser::parse_file(src, std::path::Path::new("demo.cer")).unwrap();
        let functions = crate::nested::lower(&ast).unwrap();
        let encoded = encode_sync_functions(&functions, true).unwrap();
        assert!(encoded.starts_with(CEXE_MAGIC));
        let decoded = decode_sync_functions(&encoded).unwrap();
        assert_eq!(decoded, functions);

        // Legacy v1 CEXE header (bare COMPILER_ABI without CEXE_FORMAT_VERSION) must be rejected cleanly.
        let mut legacy_v1 = encoded.clone();
        legacy_v1[4..8].copy_from_slice(&COMPILER_ABI.to_le_bytes());
        let err = decode_sync_functions(&legacy_v1).unwrap_err();
        assert!(err.contains("incompatible CEXE wire ABI"), "unexpected error: {err}");
    }
}
