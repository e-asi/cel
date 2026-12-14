//! Zero-JSON direct conversion between Cel `Term` (`std.term`) and typed MIR `Value`.
use celc_async_mir::builtins::STD_TERM_MANGLED;
use celc_mir::{
    atom::AtomId,
    heap_codec,
    ordered_map::OrderedMap,
    sum_layout::{Value, ValueShape},
};
use celc_parser::{
    float::{FloatKind, FloatValue},
    narrow::NarrowInt,
    wide::{WideInt, WideValue},
};
use std::sync::{Arc, OnceLock};

pub const TAG_NIL: u32 = 0;
pub const TAG_BOOL: u32 = 1;
pub const TAG_INT: u32 = 2;
pub const TAG_UINT: u32 = 3;
pub const TAG_FLOAT: u32 = 4;
pub const TAG_ATOM: u32 = 5;
pub const TAG_STR: u32 = 6;
pub const TAG_BIN: u32 = 7;
pub const TAG_LIST: u32 = 8;
pub const TAG_TUPLE: u32 = 9;
pub const TAG_MAP: u32 = 10;
pub const TAG_I8: u32 = 11;
pub const TAG_U8: u32 = 12;
pub const TAG_I16: u32 = 13;
pub const TAG_U16: u32 = 14;
pub const TAG_I32: u32 = 15;
pub const TAG_U32: u32 = 16;
pub const TAG_I128: u32 = 17;
pub const TAG_U128: u32 = 18;
pub const TAG_F32: u32 = 19;
pub const TAG_CHAR: u32 = 20;

const MAX_TERM_DEPTH: usize = 1024;

pub struct TermCodecPair {
    pack: Arc<heap_codec::Prepared>,
    unpack: Arc<heap_codec::Prepared>,
    wrap_record: bool,
}

fn build_codec(shape: &ValueShape) -> Result<TermCodecPair, String> {
    let wrap_record = matches!(
        shape,
        ValueShape::Enum { variants, .. }
            if matches!(
                variants.get(TAG_LIST as usize),
                Some((_, Some(ValueShape::Vector(elem)))) if matches!(elem.as_ref(), ValueShape::Struct { .. })
            )
    );
    let pack_name = heap_codec::name(shape, false)?;
    let unpack_name = heap_codec::name(shape, true)?;
    Ok(TermCodecPair {
        pack: heap_codec::prepared(&pack_name)?,
        unpack: heap_codec::prepared(&unpack_name)?,
        wrap_record,
    })
}

fn canonical_term_shape(name: &str) -> ValueShape {
    let heap_term = ValueShape::Binary;
    let list_shape = ValueShape::Vector(Box::new(heap_term.clone()));
    let map_shape = ValueShape::Map(Box::new(ValueShape::Struct {
        name: "__cel_map_entry".into(),
        fields: vec![
            ("key".into(), ValueShape::Atom),
            ("value".into(), heap_term),
        ],
    }));
    ValueShape::Enum {
        name: name.into(),
        variants: vec![
            ("Nil".into(), None),
            ("Bool".into(), Some(ValueShape::Bool)),
            ("Int".into(), Some(ValueShape::I64)),
            ("UInt".into(), Some(ValueShape::U64)),
            ("Float".into(), Some(ValueShape::Float(FloatKind::F64))),
            ("Atom".into(), Some(ValueShape::Atom)),
            ("Str".into(), Some(ValueShape::HeapText)),
            ("Bin".into(), Some(ValueShape::Binary)),
            ("List".into(), Some(list_shape.clone())),
            ("Tuple".into(), Some(list_shape)),
            ("Map".into(), Some(map_shape)),
            ("I8".into(), Some(ValueShape::Narrow(NarrowInt::I8))),
            ("U8".into(), Some(ValueShape::Narrow(NarrowInt::U8))),
            ("I16".into(), Some(ValueShape::Narrow(NarrowInt::I16))),
            ("U16".into(), Some(ValueShape::Narrow(NarrowInt::U16))),
            ("I32".into(), Some(ValueShape::Narrow(NarrowInt::I32))),
            ("U32".into(), Some(ValueShape::Narrow(NarrowInt::U32))),
            ("I128".into(), Some(ValueShape::Wide(WideInt::I128))),
            ("U128".into(), Some(ValueShape::Wide(WideInt::U128))),
            ("F32".into(), Some(ValueShape::Float(FloatKind::F32))),
            ("Char".into(), Some(ValueShape::Char)),
        ],
    }
}

fn fallback_codec() -> &'static Arc<TermCodecPair> {
    static CODEC: OnceLock<Arc<TermCodecPair>> = OnceLock::new();
    CODEC.get_or_init(|| {
        Arc::new(build_codec(&canonical_term_shape(STD_TERM_MANGLED)).expect("valid fallback Term codec"))
    })
}

fn cached_codec_for_shape(shape: &ValueShape) -> Result<Arc<TermCodecPair>, String> {
    use std::collections::HashMap;
    use std::sync::RwLock;
    type CodecCache = RwLock<HashMap<(String, String), Arc<TermCodecPair>>>;
    static CACHE: OnceLock<CodecCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    let key = match shape {
        ValueShape::Enum { name, variants } => {
            let carrier = match variants.get(TAG_LIST as usize) {
                Some((_, Some(ValueShape::Vector(elem)))) => match elem.as_ref() {
                    ValueShape::Struct { name: cname, .. } => cname.clone(),
                    _ => String::new(),
                },
                _ => String::new(),
            };
            (name.clone(), carrier)
        }
        _ => return Ok(Arc::clone(fallback_codec())),
    };
    if let Ok(guard) = cache.read() {
        if let Some(hit) = guard.get(&key) {
            return Ok(Arc::clone(hit));
        }
    }
    let built = Arc::new(build_codec(shape)?);
    if let Ok(mut guard) = cache.write() {
        guard.insert(key, Arc::clone(&built));
    }
    Ok(built)
}

pub fn is_term_shape(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::Enum { name, variants }
            if variants.len() == 21
                && (name == STD_TERM_MANGLED || name == "Term" || name == "__cel_builtin_Term")
                && variants.first().is_some_and(|(n, p)| n == "Nil" && p.is_none())
    )
}

pub struct TermFlavor<'a> {
    term_shape: Option<&'a ValueShape>,
    codec: OnceLock<Arc<TermCodecPair>>,
}

impl<'a> TermFlavor<'a> {
    pub fn from_result_shape(result_shape: Option<&'a ValueShape>) -> Self {
        let term_shape = match result_shape {
            Some(ValueShape::Result(ok_shape, _)) if is_term_shape(ok_shape) => {
                Some(ok_shape.as_ref())
            }
            _ => None,
        };
        Self {
            term_shape,
            codec: OnceLock::new(),
        }
    }

    pub fn from_codec(codec: Arc<TermCodecPair>) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(codec);
        Self {
            term_shape: None,
            codec: cell,
        }
    }

    pub fn into_cached_codec(self) -> Option<Arc<TermCodecPair>> {
        self.codec.into_inner()
    }

    pub fn resolve_codec(&self) -> Result<Arc<TermCodecPair>, String> {
        if let Some(hit) = self.codec.get() {
            return Ok(Arc::clone(hit));
        }
        let resolved = match self.term_shape {
            Some(shape) => cached_codec_for_shape(shape)?,
            None => Arc::clone(fallback_codec()),
        };
        let _ = self.codec.set(Arc::clone(&resolved));
        Ok(resolved)
    }

    fn codec(&self) -> Result<&TermCodecPair, String> {
        if let Some(hit) = self.codec.get() {
            return Ok(hit.as_ref());
        }
        let resolved = match self.term_shape {
            Some(shape) => cached_codec_for_shape(shape)?,
            None => Arc::clone(fallback_codec()),
        };
        let _ = self.codec.set(resolved);
        Ok(self.codec.get().expect("initialized codec").as_ref())
    }
}

/// Returns `Some(Some(tag))` for direct scalar `Term` variants, `Some(None)` for void (`Term::Nil`),
/// or `None` for compound shapes that require full `value_to_term` conversion.
pub fn scalar_return_tag(shape: Option<&ValueShape>) -> Option<Option<u32>> {
    let Some(shape) = shape else {
        return Some(None);
    };
    let tag = match shape {
        ValueShape::Bool => TAG_BOOL,
        ValueShape::I64 => TAG_INT,
        ValueShape::U64 => TAG_UINT,
        ValueShape::Float(FloatKind::F64) => TAG_FLOAT,
        ValueShape::Float(FloatKind::F32) => TAG_F32,
        ValueShape::Atom => TAG_ATOM,
        ValueShape::Text | ValueShape::HeapText => TAG_STR,
        ValueShape::Binary => TAG_BIN,
        ValueShape::Char => TAG_CHAR,
        ValueShape::Narrow(NarrowInt::I8) => TAG_I8,
        ValueShape::Narrow(NarrowInt::U8) => TAG_U8,
        ValueShape::Narrow(NarrowInt::I16) => TAG_I16,
        ValueShape::Narrow(NarrowInt::U16) => TAG_U16,
        ValueShape::Narrow(NarrowInt::I32) => TAG_I32,
        ValueShape::Narrow(NarrowInt::U32) => TAG_U32,
        ValueShape::Wide(WideInt::I128) => TAG_I128,
        ValueShape::Wide(WideInt::U128) => TAG_U128,
        _ => return None,
    };
    Some(Some(tag))
}

pub fn needs_codec_for_return(shape: Option<&ValueShape>) -> bool {
    match shape {
        None => false,
        Some(s) if is_term_shape(s) => false,
        Some(
            ValueShape::I64
            | ValueShape::U64
            | ValueShape::Narrow(_)
            | ValueShape::Wide(_)
            | ValueShape::Float(_)
            | ValueShape::Bool
            | ValueShape::Atom
            | ValueShape::Char
            | ValueShape::Text
            | ValueShape::HeapText
            | ValueShape::Binary,
        ) => false,
        _ => true,
    }
}

pub(crate) fn unpack_heap_term_for_shape(cell: &Value, term_shape: &ValueShape) -> Result<Value, String> {
    let flavor = TermFlavor {
        term_shape: Some(term_shape),
        codec: OnceLock::new(),
    };
    unpack_heap_term(cell, &flavor)
}

fn unpack_heap_term(cell: &Value, flavor: &TermFlavor<'_>) -> Result<Value, String> {
    let inner = match cell {
        Value::Record(fields) if fields.len() == 1 => &fields[0],
        other => other,
    };
    let pair = flavor.codec()?;
    match inner {
        Value::Owned(_) => pair.unpack.with_local_payload(inner, Clone::clone),
        Value::Bytes(_) => match pair.unpack.execute(&[inner])? {
            Value::Ok(decoded) => Ok(*decoded),
            Value::Err(msg) => Err(format!("Term heap unpack failed: {msg:?}")),
            other => Err(format!("unexpected Term heap unpack result: {other:?}")),
        },
        _ => Err("expected Heap<Term> node".into()),
    }
}

fn pack_heap_term(term: &Value, flavor: &TermFlavor<'_>) -> Result<Value, String> {
    let pair = flavor.codec()?;
    let bytes = match pair.pack.execute(&[term])? {
        Value::Ok(bytes) => *bytes,
        Value::Err(msg) => return Err(format!("Term heap pack failed: {msg:?}")),
        other => return Err(format!("unexpected Term heap pack result: {other:?}")),
    };
    if pair.wrap_record {
        Ok(Value::Record(vec![bytes]))
    } else {
        Ok(bytes)
    }
}

fn variant(tag: u32, payload: Value) -> Value {
    Value::Variant {
        tag,
        payload: Some(Box::new(payload)),
    }
}

pub fn term_nil() -> Value {
    Value::Variant {
        tag: TAG_NIL,
        payload: None,
    }
}

fn tag_name(tag: u32) -> &'static str {
    match tag {
        TAG_NIL => "Term::Nil",
        TAG_BOOL => "Term::Bool",
        TAG_INT => "Term::Int",
        TAG_UINT => "Term::UInt",
        TAG_FLOAT => "Term::Float",
        TAG_ATOM => "Term::Atom",
        TAG_STR => "Term::Str",
        TAG_BIN => "Term::Bin",
        TAG_LIST => "Term::List",
        TAG_TUPLE => "Term::Tuple",
        TAG_MAP => "Term::Map",
        TAG_I8 => "Term::I8",
        TAG_U8 => "Term::U8",
        TAG_I16 => "Term::I16",
        TAG_U16 => "Term::U16",
        TAG_I32 => "Term::I32",
        TAG_U32 => "Term::U32",
        TAG_I128 => "Term::I128",
        TAG_U128 => "Term::U128",
        TAG_F32 => "Term::F32",
        TAG_CHAR => "Term::Char",
        _ => "Term::Unknown",
    }
}

pub fn term_to_value(
    term: &Value,
    shape: &ValueShape,
    flavor: &TermFlavor<'_>,
) -> Result<Value, String> {
    term_to_value_inner(term, shape, flavor, 0)
}

fn term_to_value_inner(
    term: &Value,
    shape: &ValueShape,
    flavor: &TermFlavor<'_>,
    depth: usize,
) -> Result<Value, String> {
    if depth > MAX_TERM_DEPTH {
        return Err("apply argument nesting depth exceeded".into());
    }
    if is_term_shape(shape) {
        return Ok(term.clone());
    }
    let Value::Variant { tag, payload } = term else {
        return Err("apply argument must be a Term value".into());
    };
    let tag = *tag;
    let payload = payload.as_deref();
    match shape {
        ValueShape::I64 => match (tag, payload) {
            (TAG_INT | TAG_I8 | TAG_I16 | TAG_I32, Some(Value::I64(n))) => Ok(Value::I64(*n)),
            (TAG_U8 | TAG_U16 | TAG_U32, Some(Value::U64(n))) => Ok(Value::I64(*n as i64)),
            _ => Err(format!("apply argument type mismatch: expected i64, got {}", tag_name(tag))),
        },
        ValueShape::U64 => match (tag, payload) {
            (TAG_UINT | TAG_U8 | TAG_U16 | TAG_U32, Some(Value::U64(n))) => Ok(Value::U64(*n)),
            (TAG_INT | TAG_I8 | TAG_I16 | TAG_I32, Some(Value::I64(n))) if *n >= 0 => {
                Ok(Value::U64(*n as u64))
            }
            _ => Err(format!("apply argument type mismatch: expected u64, got {}", tag_name(tag))),
        },
        ValueShape::Narrow(kind) => {
            let signed_val = match (tag, payload) {
                (TAG_INT | TAG_I8 | TAG_I16 | TAG_I32, Some(Value::I64(n))) => Some(i128::from(*n)),
                (TAG_UINT | TAG_U8 | TAG_U16 | TAG_U32, Some(Value::U64(n))) => {
                    Some(i128::from(*n))
                }
                _ => None,
            };
            if let Some(v) = signed_val {
                if let Some(narrow) = celc_mir::sum_layout::narrow_literal(*kind, v) {
                    return Ok(narrow);
                }
                return Err(format!(
                    "apply argument out of range for {}: {v}",
                    kind.name()
                ));
            }
            Err(format!(
                "apply argument type mismatch: expected {}, got {}",
                kind.name(),
                tag_name(tag)
            ))
        }
        ValueShape::Wide(WideInt::I128) => match (tag, payload) {
            (TAG_I128, Some(Value::Wide(WideValue::I128(n)))) => {
                Ok(Value::Wide(WideValue::I128(*n)))
            }
            (TAG_INT | TAG_I8 | TAG_I16 | TAG_I32, Some(Value::I64(n))) => {
                Ok(Value::Wide(WideValue::I128(i128::from(*n))))
            }
            (TAG_UINT | TAG_U8 | TAG_U16 | TAG_U32, Some(Value::U64(n))) => {
                Ok(Value::Wide(WideValue::I128(i128::from(*n))))
            }
            _ => Err(format!(
                "apply argument type mismatch: expected i128, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Wide(WideInt::U128) => match (tag, payload) {
            (TAG_U128, Some(Value::Wide(WideValue::U128(n)))) => {
                Ok(Value::Wide(WideValue::U128(*n)))
            }
            (TAG_UINT | TAG_U8 | TAG_U16 | TAG_U32, Some(Value::U64(n))) => {
                Ok(Value::Wide(WideValue::U128(u128::from(*n))))
            }
            (TAG_INT | TAG_I8 | TAG_I16 | TAG_I32, Some(Value::I64(n))) if *n >= 0 => {
                Ok(Value::Wide(WideValue::U128(*n as u128)))
            }
            _ => Err(format!(
                "apply argument type mismatch: expected u128, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Float(FloatKind::F64) => match (tag, payload) {
            (TAG_FLOAT, Some(Value::Float(FloatValue::F64(bits)))) => {
                Ok(Value::Float(FloatValue::F64(*bits)))
            }
            (TAG_F32, Some(Value::Float(FloatValue::F32(bits)))) => {
                Ok(Value::Float(FloatValue::F64(f64::from(f32::from_bits(*bits)).to_bits())))
            }
            _ => Err(format!("apply argument type mismatch: expected f64, got {}", tag_name(tag))),
        },
        ValueShape::Float(FloatKind::F32) => match (tag, payload) {
            (TAG_F32, Some(Value::Float(FloatValue::F32(bits)))) => {
                Ok(Value::Float(FloatValue::F32(*bits)))
            }
            (TAG_FLOAT, Some(Value::Float(FloatValue::F64(bits)))) => {
                let narrowed = f64::from_bits(*bits) as f32;
                if !narrowed.is_finite() {
                    return Err("apply argument f64 overflows f32".into());
                }
                Ok(Value::Float(FloatValue::F32(narrowed.to_bits())))
            }
            _ => Err(format!("apply argument type mismatch: expected f32, got {}", tag_name(tag))),
        },
        ValueShape::Bool => match (tag, payload) {
            (TAG_BOOL, Some(Value::Bool(b))) => Ok(Value::Bool(*b)),
            _ => Err(format!("apply argument type mismatch: expected bool, got {}", tag_name(tag))),
        },
        ValueShape::Char => match (tag, payload) {
            (TAG_CHAR, Some(Value::Char(c))) => Ok(Value::Char(*c)),
            _ => Err(format!("apply argument type mismatch: expected char, got {}", tag_name(tag))),
        },
        ValueShape::Atom => match (tag, payload) {
            (TAG_ATOM, Some(Value::Atom(a))) => Ok(Value::Atom(*a)),
            _ => Err(format!("apply argument type mismatch: expected atom, got {}", tag_name(tag))),
        },
        ValueShape::Text | ValueShape::HeapText => match (tag, payload) {
            (TAG_STR, Some(Value::Text(s))) => Ok(Value::Text(s.clone())),
            _ => Err(format!(
                "apply argument type mismatch: expected String, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Binary => match (tag, payload) {
            (TAG_BIN, Some(Value::Bytes(b))) => Ok(Value::Bytes(b.clone())),
            _ => Err(format!(
                "apply argument type mismatch: expected Binary, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Vector(elem_shape) => match (tag, payload) {
            (TAG_LIST, Some(Value::Vector { elements, .. })) => {
                let mut out = Vec::with_capacity(elements.len());
                for cell in elements.iter() {
                    let elem_term = unpack_heap_term(cell, flavor)?;
                    out.push(term_to_value_inner(&elem_term, elem_shape, flavor, depth + 1)?);
                }
                Ok(Value::Vector {
                    capacity: out.len(),
                    elements: out.into(),
                })
            }
            _ => Err(format!(
                "apply argument type mismatch: expected Vec, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Array(elem_shape, expected_len) => match (tag, payload) {
            (TAG_LIST, Some(Value::Vector { elements, .. })) => {
                if elements.len() != *expected_len {
                    return Err(format!(
                        "apply argument array length mismatch: expected {expected_len}, got {}",
                        elements.len()
                    ));
                }
                let mut out = Vec::with_capacity(elements.len());
                for cell in elements.iter() {
                    let elem_term = unpack_heap_term(cell, flavor)?;
                    out.push(term_to_value_inner(&elem_term, elem_shape, flavor, depth + 1)?);
                }
                Ok(Value::Array(out))
            }
            _ => Err(format!(
                "apply argument type mismatch: expected Array, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Slice(elem_shape) => match (tag, payload) {
            (TAG_LIST, Some(Value::Vector { elements, .. })) => {
                let mut out = Vec::with_capacity(elements.len());
                for cell in elements.iter() {
                    let elem_term = unpack_heap_term(cell, flavor)?;
                    out.push(term_to_value_inner(&elem_term, elem_shape, flavor, depth + 1)?);
                }
                Ok(Value::Slice(out))
            }
            _ => Err(format!(
                "apply argument type mismatch: expected Slice, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Map(entry_shape) => {
            let ValueShape::Struct { fields, .. } = entry_shape.as_ref() else {
                return Err("invalid map entry shape".into());
            };
            let [(_, key_shape), (_, val_shape)] = fields.as_slice() else {
                return Err("invalid map entry fields".into());
            };
            match (tag, payload) {
                (TAG_MAP, Some(Value::Map(map))) => {
                    let mut out = OrderedMap::default();
                    for (k, cell) in map.iter() {
                        let key_val = match (key_shape, k) {
                            (ValueShape::Atom, Value::Atom(a)) => Value::Atom(*a),
                            (ValueShape::Text | ValueShape::HeapText, Value::Atom(a)) => {
                                Value::Text(a.as_str().to_owned())
                            }
                            _ => {
                                return Err(
                                    "apply Map argument requires atom or String map keys".into()
                                )
                            }
                        };
                        let val_term = unpack_heap_term(cell, flavor)?;
                        let val = term_to_value_inner(&val_term, val_shape, flavor, depth + 1)?;
                        out.put(key_val, val);
                    }
                    Ok(Value::Map(out))
                }
                _ => Err(format!(
                    "apply argument type mismatch: expected Map, got {}",
                    tag_name(tag)
                )),
            }
        }
        ValueShape::Option(inner) => {
            if tag == TAG_NIL {
                Ok(Value::None)
            } else {
                Ok(Value::Some(Box::new(term_to_value_inner(
                    term,
                    inner,
                    flavor,
                    depth + 1,
                )?)))
            }
        }
        ValueShape::Result(ok_shape, err_shape) => match (tag, payload) {
            (TAG_TUPLE, Some(Value::Vector { elements, .. })) if elements.len() == 2 => {
                let first = unpack_heap_term(&elements[0], flavor)?;
                let second = unpack_heap_term(&elements[1], flavor)?;
                let Value::Variant {
                    tag: TAG_ATOM,
                    payload: Some(atom_val),
                } = first
                else {
                    return Err("apply Result argument expects {'ok', val} or {'error', err}".into());
                };
                let Value::Atom(tag_atom) = *atom_val else {
                    return Err("invalid atom tag in Result Term".into());
                };
                match tag_atom.as_str() {
                    "ok" => Ok(Value::Ok(Box::new(term_to_value_inner(
                        &second,
                        ok_shape,
                        flavor,
                        depth + 1,
                    )?))),
                    "error" | "err" => Ok(Value::Err(Box::new(term_to_value_inner(
                        &second,
                        err_shape,
                        flavor,
                        depth + 1,
                    )?))),
                    other => Err(format!(
                        "apply Result argument expects 'ok' or 'error' tag, got '{other}'"
                    )),
                }
            }
            _ => Err(format!(
                "apply argument type mismatch: expected Result tuple, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Struct { name, fields } if shape.is_tuple() => match (tag, payload) {
            (TAG_TUPLE, Some(Value::Vector { elements, .. })) => {
                if elements.len() != fields.len() {
                    return Err(format!(
                        "apply argument tuple arity mismatch: expected {}, got {}",
                        fields.len(),
                        elements.len()
                    ));
                }
                let mut out = Vec::with_capacity(fields.len());
                for (cell, (_, field_shape)) in elements.iter().zip(fields) {
                    let elem_term = unpack_heap_term(cell, flavor)?;
                    out.push(term_to_value_inner(&elem_term, field_shape, flavor, depth + 1)?);
                }
                Ok(Value::Record(out))
            }
            _ => Err(format!(
                "apply argument type mismatch: expected tuple {name}, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Struct { name, fields } => match (tag, payload) {
            (TAG_MAP, Some(Value::Map(map))) => {
                let mut out = Vec::with_capacity(fields.len());
                for (field_name, field_shape) in fields {
                    let key = Value::Atom(
                        AtomId::try_intern(field_name)
                            .map_err(|e| format!("invalid struct field atom {field_name}: {e}"))?,
                    );
                    let cell = map.get(&key).ok_or_else(|| {
                        format!("apply struct {name} argument missing field '{field_name}'")
                    })?;
                    let field_term = unpack_heap_term(cell, flavor)?;
                    out.push(term_to_value_inner(&field_term, field_shape, flavor, depth + 1)?);
                }
                Ok(Value::Record(out))
            }
            _ => Err(format!(
                "apply argument type mismatch: expected Map for struct {name}, got {}",
                tag_name(tag)
            )),
        },
        ValueShape::Enum { name, variants } => match (tag, payload) {
            (TAG_ATOM, Some(Value::Atom(a))) => {
                let target = a.as_str();
                for (idx, (vname, vpayload)) in variants.iter().enumerate() {
                    if vname == target && vpayload.is_none() {
                        return Ok(Value::Variant {
                            tag: idx as u32,
                            payload: None,
                        });
                    }
                }
                Err(format!(
                    "apply enum {name} has no unit variant '{target}'"
                ))
            }
            (TAG_TUPLE, Some(Value::Vector { elements, .. })) if elements.len() == 2 => {
                let first = unpack_heap_term(&elements[0], flavor)?;
                let second = unpack_heap_term(&elements[1], flavor)?;
                let Value::Variant {
                    tag: TAG_ATOM,
                    payload: Some(atom_val),
                } = first
                else {
                    return Err(format!(
                        "apply enum {name} expects 'Variant or {{'Variant, payload}}"
                    ));
                };
                let Value::Atom(vatom) = *atom_val else {
                    return Err("invalid atom in enum Term".into());
                };
                let target = vatom.as_str();
                for (idx, (vname, vpayload)) in variants.iter().enumerate() {
                    if vname == target {
                        let Some(pshape) = vpayload else {
                            return Err(format!(
                                "apply enum {name}::{target} does not take a payload"
                            ));
                        };
                        let val = term_to_value_inner(&second, pshape, flavor, depth + 1)?;
                        return Ok(Value::Variant {
                            tag: idx as u32,
                            payload: Some(Box::new(val)),
                        });
                    }
                }
                Err(format!("apply enum {name} has no variant '{target}'"))
            }
            _ => Err(format!(
                "apply argument type mismatch: expected enum {name}, got {}",
                tag_name(tag)
            )),
        },
    }
}

pub fn value_to_term(
    value: &Value,
    shape: &ValueShape,
    flavor: &TermFlavor<'_>,
) -> Result<Value, String> {
    value_to_term_inner(value, shape, flavor, 0)
}

fn value_to_term_inner(
    value: &Value,
    shape: &ValueShape,
    flavor: &TermFlavor<'_>,
    depth: usize,
) -> Result<Value, String> {
    if depth > MAX_TERM_DEPTH {
        return Err("apply return value nesting depth exceeded".into());
    }
    if is_term_shape(shape) {
        return Ok(value.clone());
    }
    match (shape, value) {
        (ValueShape::I64, Value::I64(n)) => Ok(variant(TAG_INT, Value::I64(*n))),
        (ValueShape::U64, Value::U64(n)) => Ok(variant(TAG_UINT, Value::U64(*n))),
        (ValueShape::Narrow(NarrowInt::I8), Value::I64(n)) => Ok(variant(TAG_I8, Value::I64(*n))),
        (ValueShape::Narrow(NarrowInt::U8), Value::U64(n)) => Ok(variant(TAG_U8, Value::U64(*n))),
        (ValueShape::Narrow(NarrowInt::I16), Value::I64(n)) => Ok(variant(TAG_I16, Value::I64(*n))),
        (ValueShape::Narrow(NarrowInt::U16), Value::U64(n)) => Ok(variant(TAG_U16, Value::U64(*n))),
        (ValueShape::Narrow(NarrowInt::I32), Value::I64(n)) => Ok(variant(TAG_I32, Value::I64(*n))),
        (ValueShape::Narrow(NarrowInt::U32), Value::U64(n)) => Ok(variant(TAG_U32, Value::U64(*n))),
        (ValueShape::Wide(WideInt::I128), Value::Wide(WideValue::I128(n))) => {
            Ok(variant(TAG_I128, Value::Wide(WideValue::I128(*n))))
        }
        (ValueShape::Wide(WideInt::U128), Value::Wide(WideValue::U128(n))) => {
            Ok(variant(TAG_U128, Value::Wide(WideValue::U128(*n))))
        }
        (ValueShape::Float(FloatKind::F64), Value::Float(FloatValue::F64(b))) => {
            Ok(variant(TAG_FLOAT, Value::Float(FloatValue::F64(*b))))
        }
        (ValueShape::Float(FloatKind::F32), Value::Float(FloatValue::F32(b))) => {
            Ok(variant(TAG_F32, Value::Float(FloatValue::F32(*b))))
        }
        (ValueShape::Bool, Value::Bool(b)) => Ok(variant(TAG_BOOL, Value::Bool(*b))),
        (ValueShape::Char, Value::Char(c)) => Ok(variant(TAG_CHAR, Value::Char(*c))),
        (ValueShape::Atom, Value::Atom(a)) => Ok(variant(TAG_ATOM, Value::Atom(*a))),
        (ValueShape::Text | ValueShape::HeapText, Value::Text(s)) => {
            Ok(variant(TAG_STR, Value::Text(s.clone())))
        }
        (ValueShape::Binary, Value::Bytes(b)) => Ok(variant(TAG_BIN, Value::Bytes(b.clone()))),
        (ValueShape::Vector(elem_shape), Value::Vector { elements, .. }) => {
            pack_sequence(TAG_LIST, elements.iter(), elem_shape, flavor, depth + 1)
        }
        (ValueShape::Array(elem_shape, _), Value::Array(elements))
        | (ValueShape::Slice(elem_shape), Value::Slice(elements)) => {
            pack_sequence(TAG_LIST, elements.iter(), elem_shape, flavor, depth + 1)
        }
        (ValueShape::Map(entry_shape), Value::Map(map)) => {
            let ValueShape::Struct { fields, .. } = entry_shape.as_ref() else {
                return Err("invalid map entry shape".into());
            };
            let [(_, _key_shape), (_, val_shape)] = fields.as_slice() else {
                return Err("invalid map entry fields".into());
            };
            let mut out = OrderedMap::default();
            for (k, v) in map.iter() {
                let atom_key = match k {
                    Value::Atom(a) => Value::Atom(*a),
                    Value::Text(s) => Value::Atom(
                        AtomId::try_intern(s)
                            .map_err(|e| format!("cannot intern map key '{s}' as atom: {e}"))?,
                    ),
                    _ => return Err("apply Map return requires atom or String keys".into()),
                };
                let val_term = value_to_term_inner(v, val_shape, flavor, depth + 1)?;
                out.put(atom_key, pack_heap_term(&val_term, flavor)?);
            }
            Ok(variant(TAG_MAP, Value::Map(out)))
        }
        (ValueShape::Option(_), Value::None) => Ok(term_nil()),
        (ValueShape::Option(inner), Value::Some(v)) => {
            value_to_term_inner(v, inner, flavor, depth + 1)
        }
        (ValueShape::Result(ok_shape, _), Value::Ok(v)) => {
            let tag_term = variant(
                TAG_ATOM,
                Value::Atom(AtomId::try_intern("ok").map_err(|e| e.to_string())?),
            );
            let val_term = value_to_term_inner(v, ok_shape, flavor, depth + 1)?;
            let elems = vec![
                pack_heap_term(&tag_term, flavor)?,
                pack_heap_term(&val_term, flavor)?,
            ];
            Ok(variant(
                TAG_TUPLE,
                Value::Vector {
                    capacity: elems.len(),
                    elements: elems.into(),
                },
            ))
        }
        (ValueShape::Result(_, err_shape), Value::Err(e)) => {
            let tag_term = variant(
                TAG_ATOM,
                Value::Atom(AtomId::try_intern("error").map_err(|e| e.to_string())?),
            );
            let err_term = value_to_term_inner(e, err_shape, flavor, depth + 1)?;
            let elems = vec![
                pack_heap_term(&tag_term, flavor)?,
                pack_heap_term(&err_term, flavor)?,
            ];
            Ok(variant(
                TAG_TUPLE,
                Value::Vector {
                    capacity: elems.len(),
                    elements: elems.into(),
                },
            ))
        }
        (ValueShape::Struct { fields, .. }, Value::Record(values)) if shape.is_tuple() => {
            let mut elems = Vec::with_capacity(values.len());
            for (v, (_, fshape)) in values.iter().zip(fields) {
                let item = value_to_term_inner(v, fshape, flavor, depth + 1)?;
                elems.push(pack_heap_term(&item, flavor)?);
            }
            Ok(variant(
                TAG_TUPLE,
                Value::Vector {
                    capacity: elems.len(),
                    elements: elems.into(),
                },
            ))
        }
        (ValueShape::Struct { name, fields }, Value::Record(values))
            if name == "Json" && fields.len() == 1 && fields[0].0 == "__encoded_json" =>
        {
            let [Value::Text(raw)] = values.as_slice() else {
                return Err("invalid Json payload".into());
            };
            let parsed: serde_json::Value =
                serde_json::from_str(raw).map_err(|e| format!("invalid Json payload: {e}"))?;
            json_to_term(&parsed, flavor, depth + 1)
        }
        (ValueShape::Struct { fields, .. }, Value::Record(values)) => {
            let mut out = OrderedMap::default();
            for ((fname, fshape), v) in fields.iter().zip(values) {
                let key = Value::Atom(
                    AtomId::try_intern(fname)
                        .map_err(|e| format!("invalid struct field atom '{fname}': {e}"))?,
                );
                let item = value_to_term_inner(v, fshape, flavor, depth + 1)?;
                out.put(key, pack_heap_term(&item, flavor)?);
            }
            Ok(variant(TAG_MAP, Value::Map(out)))
        }
        (ValueShape::Enum { variants, .. }, Value::Variant { tag, payload }) => {
            let Some((vname, vshape)) = variants.get(*tag as usize) else {
                return Err(format!("invalid enum variant tag {tag}"));
            };
            let vatom = AtomId::try_intern(vname).map_err(|e| e.to_string())?;
            let tag_term = variant(TAG_ATOM, Value::Atom(vatom));
            match (vshape, payload) {
                (None, None) => Ok(tag_term),
                (Some(pshape), Some(pval)) => {
                    let payload_term = value_to_term_inner(pval, pshape, flavor, depth + 1)?;
                    let elems = vec![
                        pack_heap_term(&tag_term, flavor)?,
                        pack_heap_term(&payload_term, flavor)?,
                    ];
                    Ok(variant(
                        TAG_TUPLE,
                        Value::Vector {
                            capacity: elems.len(),
                            elements: elems.into(),
                        },
                    ))
                }
                _ => Err(format!("enum variant '{vname}' payload mismatch")),
            }
        }
        _ => Err("apply return value does not match declared signature".into()),
    }
}

fn pack_sequence<'a>(
    tag: u32,
    items: impl Iterator<Item = &'a Value>,
    elem_shape: &ValueShape,
    flavor: &TermFlavor<'_>,
    depth: usize,
) -> Result<Value, String> {
    let mut packed = Vec::new();
    for item in items {
        let item_term = value_to_term_inner(item, elem_shape, flavor, depth)?;
        packed.push(pack_heap_term(&item_term, flavor)?);
    }
    Ok(variant(
        tag,
        Value::Vector {
            capacity: packed.len(),
            elements: packed.into(),
        },
    ))
}


fn json_to_term(
    j: &serde_json::Value,
    flavor: &TermFlavor<'_>,
    depth: usize,
) -> Result<Value, String> {
    if depth > MAX_TERM_DEPTH {
        return Err("apply Json return nesting depth exceeded".into());
    }
    match j {
        serde_json::Value::Null => Ok(term_nil()),
        serde_json::Value::Bool(b) => Ok(variant(TAG_BOOL, Value::Bool(*b))),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(variant(TAG_INT, Value::I64(i)))
            } else if let Some(u) = n.as_u64() {
                Ok(variant(TAG_UINT, Value::U64(u)))
            } else if let Some(f) = n.as_f64() {
                Ok(variant(TAG_FLOAT, Value::Float(FloatValue::F64(f.to_bits()))))
            } else {
                Err("unsupported Json number".into())
            }
        }
        serde_json::Value::String(s) => Ok(variant(TAG_STR, Value::Text(s.clone()))),
        serde_json::Value::Array(items) => {
            let mut packed = Vec::with_capacity(items.len());
            for item in items {
                let t = json_to_term(item, flavor, depth + 1)?;
                packed.push(pack_heap_term(&t, flavor)?);
            }
            Ok(variant(
                TAG_LIST,
                Value::Vector {
                    capacity: packed.len(),
                    elements: packed.into(),
                },
            ))
        }
        serde_json::Value::Object(map) => {
            let mut out = OrderedMap::default();
            for (k, v) in map {
                let key = Value::Atom(
                    AtomId::try_intern(k)
                        .map_err(|e| format!("cannot intern Json key '{k}' as atom: {e}"))?,
                );
                let t = json_to_term(v, flavor, depth + 1)?;
                out.put(key, pack_heap_term(&t, flavor)?);
            }
            Ok(variant(TAG_MAP, Value::Map(out)))
        }
    }
}
