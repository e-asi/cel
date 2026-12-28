//! VM bridge between Cel `Value` and the four ETS row tables (`EtsSet`, `EtsOrderedSet`,
//! `EtsBag`, `EtsDuplicateBag`).

use super::reclaim::ManagedTable;
use cel_table::ets::{
    CellValue, CmpOp, ColSlot, ColType, CounterOp, EtsBag, EtsDuplicateBag, EtsError,
    EtsOrderedSet, EtsSet, KeyAtom, KeyKind, KeyRef, RowFilter, RowPayload, RowSchema,
    ScalarKind, VarKind,
};
use cel_table::SmallBytes;
use celc_mir::atom::AtomId;
use celc_mir::sum_layout::{FloatKind, FloatValue, NarrowInt, SharedBytes, Value, ValueShape, WideInt};
use std::sync::OnceLock;
use std::sync::Arc;

pub(super) fn is_write_op(op: &str) -> bool {
    matches!(
        op,
        "insert"
            | "insert_new"
            | "insert_many"
            | "update_element"
            | "update_elements"
            | "update_counter"
            | "update_counter_capped"
            | "update_counter_default"
            | "compare_exchange"
            | "take"
            | "delete"
            | "delete_object"
            | "delete_all_objects"
            | "clear"
            | "remove_range"
            | "safe_fixtable"
            | "insert_u64_4"
            | "update_counter_u64"
            | "update_element_u64"
            | "delete_u64"
            | "select_delete_filter"
    )
}

pub(super) fn parse_schema(cols_spec: &str, key_cols: &[usize]) -> Result<Arc<RowSchema>, String> {
    let mut col_types = Vec::new();
    for raw in cols_spec.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let ct = match token {
            "u64" => ColType::Fixed(ScalarKind::U64),
            "i64" => ColType::Fixed(ScalarKind::I64),
            "f64" => ColType::Fixed(ScalarKind::F64),
            "bool" => ColType::Fixed(ScalarKind::Bool),
            "atom" => ColType::Fixed(ScalarKind::Atom),
            "char" => ColType::Fixed(ScalarKind::Char),
            "string" | "String" => ColType::Var(VarKind::String),
            "binary" | "Binary" => ColType::Var(VarKind::Binary),
            "term" | "Term" => ColType::Var(VarKind::Term),
            "encoded" => ColType::Var(VarKind::Encoded),
            other => return Err(format!("unknown ets column type `{other}`")),
        };
        col_types.push(ct);
    }
    if col_types.is_empty() {
        return Err("ets schema requires at least one column".into());
    }
    for &kc in key_cols {
        if kc >= col_types.len() {
            return Err(format!("ets keypos {kc} out of bounds for {} columns", col_types.len()));
        }
    }
    Ok(Arc::new(RowSchema::with_key_cols(&col_types, key_cols)))
}

pub(super) fn create(op: &str, args: &[Value]) -> Result<ManagedTable, String> {
    let (kind, cols_spec, key_cols) = match (op, args) {
        ("new_set", [Value::Text(spec), Value::U64(kp)]) => ("set", spec.as_str(), vec![*kp as usize]),
        ("new_ordered_set", [Value::Text(spec), Value::U64(kp)]) => ("ordered_set", spec.as_str(), vec![*kp as usize]),
        ("new_bag", [Value::Text(spec), Value::U64(kp)]) => ("bag", spec.as_str(), vec![*kp as usize]),
        ("new_duplicate_bag", [Value::Text(spec), Value::U64(kp)]) => ("duplicate_bag", spec.as_str(), vec![*kp as usize]),
        ("new", [Value::Text(kind), Value::Text(spec), Value::U64(kp)]) => {
            (kind.as_str(), spec.as_str(), vec![*kp as usize])
        }
        ("new_tuple_key", [Value::Text(kind), Value::Text(spec), Value::Vector { elements, .. }]) => {
            let mut kcs = Vec::with_capacity(elements.len());
            for el in elements.iter() {
                match el {
                    Value::U64(c) => kcs.push(*c as usize),
                    _ => return Err("ets tuple key columns must be u64".into()),
                }
            }
            if kcs.is_empty() {
                return Err("ets tuple key requires at least one column".into());
            }
            (kind.as_str(), spec.as_str(), kcs)
        }
        _ => return Err("invalid ets constructor arguments".into()),
    };

    let schema = parse_schema(cols_spec, &key_cols)?;
    Ok(match kind {
        "set" => ManagedTable::EtsSet(EtsSet::new(schema)),
        "ordered_set" => ManagedTable::EtsOrderedSet(EtsOrderedSet::new(schema)),
        "bag" => ManagedTable::EtsBag(EtsBag::new(schema)),
        "duplicate_bag" => ManagedTable::EtsDuplicateBag(EtsDuplicateBag::new(schema)),
        other => return Err(format!("unknown ets table kind `{other}`")),
    })
}

pub(crate) fn err_msg(e: EtsError) -> String {
    match e {
        EtsError::InvalidColumn(c) => format!("ets column index {c} out of bounds"),
        EtsError::ImmutableKeyColumn(c) => format!("cannot mutate ets key column {c} in place"),
        EtsError::TypeMismatch { col } => format!("ets column {col} type mismatch"),
        EtsError::NotACounterColumn(c) => format!("ets column {c} is not an integer counter"),
        EtsError::Overflow => "ets counter overflow".into(),
        EtsError::KeyNotFound => "ets key not found".into(),
        EtsError::KeyKindMismatch => "ets key type mismatch".into(),
        EtsError::RowShapeMismatch => "ets row shape mismatch".into(),
    }
}

fn shared_bytes(sb: &SmallBytes) -> SharedBytes {
    if let Some(arc) = sb.as_heap_arc() {
        SharedBytes::from(Arc::clone(arc))
    } else if let Ok(word) = <[u8; 8]>::try_from(sb.as_slice()) {
        SharedBytes::from(word)
    } else {
        SharedBytes::from(sb.as_slice())
    }
}


fn find_term_shape(shape: &ValueShape) -> Option<&ValueShape> {
    if super::is_term_shape(shape) {
        return Some(shape);
    }
    match shape {
        ValueShape::Result(ok, _) => find_term_shape(ok),
        ValueShape::Option(inner) | ValueShape::Vector(inner) => find_term_shape(inner),
        ValueShape::Struct { fields, .. } => {
            fields.iter().find_map(|(_, f_shape)| find_term_shape(f_shape))
        }
        _ => None,
    }
}

fn extract_term_shape(expected: Option<&ValueShape>) -> Option<&ValueShape> {
    find_term_shape(expected?)
}

fn select_page_to_value(
    schema: &RowSchema,
    page: cel_table::ets::SelectPage,
    term_shape: Option<&ValueShape>,
) -> Result<Value, String> {
    let rows = row_vec_to_value(schema, page.rows, term_shape)?;
    let cont = match page.continuation {
        Some(cursor) => Value::Some(Box::new(Value::U64(cursor))),
        None => Value::None,
    };
    Ok(Value::Record(vec![rows, cont]))
}

fn build_canonical_term_shape(name: &str) -> ValueShape {
    let heap_term = ValueShape::Struct {
        name: "Heap".into(),
        fields: vec![("bytes".into(), ValueShape::Binary)],
    };
    let heap_vec = ValueShape::Vector(Box::new(heap_term.clone()));
    let heap_map = ValueShape::Map(Box::new(ValueShape::Struct {
        name: "__cel_map_entry".into(),
        fields: vec![("key".into(), ValueShape::Atom), ("value".into(), heap_term)],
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
            ("List".into(), Some(heap_vec.clone())),
            ("Tuple".into(), Some(heap_vec)),
            ("Map".into(), Some(heap_map)),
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

fn canonical_term_shapes() -> &'static [ValueShape; 3] {
    static SHAPES: OnceLock<[ValueShape; 3]> = OnceLock::new();
    SHAPES.get_or_init(|| {
        [
            build_canonical_term_shape("__cel_type_3_std_4_term_4_Term"),
            build_canonical_term_shape("__cel_mod_3_std_4_term__Term"),
            build_canonical_term_shape("Term"),
        ]
    })
}

fn canonical_term_digests() -> &'static [[u8; 16]; 3] {
    static DIGESTS: OnceLock<[[u8; 16]; 3]> = OnceLock::new();
    DIGESTS.get_or_init(|| {
        let shapes = canonical_term_shapes();
        [
            celc_mir::value_wire::descriptor_digest(
                celc_mir::value_wire::descriptor(&shapes[0]).expect("term0").as_bytes(),
            ),
            celc_mir::value_wire::descriptor_digest(
                celc_mir::value_wire::descriptor(&shapes[1]).expect("term1").as_bytes(),
            ),
            celc_mir::value_wire::descriptor_digest(
                celc_mir::value_wire::descriptor(&shapes[2]).expect("term2").as_bytes(),
            ),
        ]
    })
}

fn resolve_term_digest(term_shape: &ValueShape) -> Result<[u8; 16], String> {
    if let ValueShape::Enum { name, variants } = term_shape {
        if variants.len() == 21 {
            let digests = canonical_term_digests();
            match name.as_str() {
                "__cel_type_3_std_4_term_4_Term" if *term_shape == canonical_term_shapes()[0] => {
                    return Ok(digests[0]);
                }
                "__cel_mod_3_std_4_term__Term" if *term_shape == canonical_term_shapes()[1] => {
                    return Ok(digests[1]);
                }
                "Term" if *term_shape == canonical_term_shapes()[2] => {
                    return Ok(digests[2]);
                }
                _ => {}
            }
        }
    }
    let desc = celc_mir::value_wire::descriptor(term_shape).map_err(|e| e.0)?;
    if celc_mir::owned_boundary::descriptor_has_carrier(&desc) {
        return Err("unexpected process-local carrier in Term shape".into());
    }
    Ok(celc_mir::value_wire::descriptor_digest(desc.as_bytes()))
}

pub(crate) fn default_term_shape() -> &'static ValueShape {
    &canonical_term_shapes()[0]
}

#[inline]
fn box_term_heap_digested(
    term_shape: &ValueShape,
    digest: &[u8; 16],
    term_val: &Value,
) -> Result<Value, String> {
    const MAGIC2: &[u8; 8] = b"CELVAL02";
    if let Value::Variant { tag, payload } = term_val {
        match (*tag, payload.as_deref()) {
            (0, None) => {
                let mut buf = [0u8; 29];
                buf[..8].copy_from_slice(MAGIC2);
                buf[8..12].copy_from_slice(&1u32.to_le_bytes());
                buf[12..28].copy_from_slice(digest);
                buf[28] = 0;
                return Ok(Value::Record(vec![Value::Bytes(SharedBytes::from(&buf[..]))]));
            }
            (1, Some(Value::Bool(b))) => {
                let mut buf = [0u8; 30];
                buf[..8].copy_from_slice(MAGIC2);
                buf[8..12].copy_from_slice(&2u32.to_le_bytes());
                buf[12..28].copy_from_slice(digest);
                buf[28] = 1;
                buf[29] = u8::from(*b);
                return Ok(Value::Record(vec![Value::Bytes(SharedBytes::from(&buf[..]))]));
            }
            (2, Some(Value::I64(n))) => {
                let mut buf = [0u8; 37];
                buf[..8].copy_from_slice(MAGIC2);
                buf[8..12].copy_from_slice(&9u32.to_le_bytes());
                buf[12..28].copy_from_slice(digest);
                buf[28] = 2;
                buf[29..37].copy_from_slice(&n.to_le_bytes());
                return Ok(Value::Record(vec![Value::Bytes(SharedBytes::from(&buf[..]))]));
            }
            (3, Some(Value::U64(n))) => {
                let mut buf = [0u8; 37];
                buf[..8].copy_from_slice(MAGIC2);
                buf[8..12].copy_from_slice(&9u32.to_le_bytes());
                buf[12..28].copy_from_slice(digest);
                buf[28] = 3;
                buf[29..37].copy_from_slice(&n.to_le_bytes());
                return Ok(Value::Record(vec![Value::Bytes(SharedBytes::from(&buf[..]))]));
            }
            (4, Some(Value::Float(FloatValue::F64(bits)))) => {
                let mut buf = [0u8; 37];
                buf[..8].copy_from_slice(MAGIC2);
                buf[8..12].copy_from_slice(&9u32.to_le_bytes());
                buf[12..28].copy_from_slice(digest);
                buf[28] = 4;
                buf[29..37].copy_from_slice(&bits.to_le_bytes());
                return Ok(Value::Record(vec![Value::Bytes(SharedBytes::from(&buf[..]))]));
            }
            (20, Some(Value::Char(c))) => {
                let mut buf = [0u8; 33];
                buf[..8].copy_from_slice(MAGIC2);
                buf[8..12].copy_from_slice(&5u32.to_le_bytes());
                buf[12..28].copy_from_slice(digest);
                buf[28] = 20;
                buf[29..33].copy_from_slice(&(*c as u32).to_le_bytes());
                return Ok(Value::Record(vec![Value::Bytes(SharedBytes::from(&buf[..]))]));
            }
            _ => {}
        }
    }
    let wire = celc_mir::value_wire::encode_digested(term_shape, digest, term_val).map_err(|e| e.0)?;
    Ok(Value::Record(vec![Value::Bytes(wire.into())]))
}

fn box_term_heap(term_shape: &ValueShape, term_val: &Value) -> Result<Value, String> {
    if let Ok(digest) = resolve_term_digest(term_shape) {
        return box_term_heap_digested(term_shape, &digest, term_val);
    }
    let wire = celc_mir::value_wire::encode(term_shape, term_val).map_err(|e| e.0)?;
    Ok(Value::Record(vec![Value::Bytes(wire.into())]))
}

fn unbox_term_heap(val: &Value) -> Result<Value, String> {
    let inner = match val {
        Value::Record(fields) if fields.len() == 1 => &fields[0],
        other => other,
    };
    match inner {
        Value::Owned(handle) => celc_mir::heap_codec::read_lazy_heap_value(handle.raw()),
        Value::Bytes(wire) => {
            for shape in canonical_term_shapes() {
                if let Ok(decoded) = celc_mir::value_wire::decode(shape, wire.as_slice()) {
                    return Ok(decoded);
                }
            }
            Ok(val.clone())
        }
        _ => Ok(val.clone()),
    }
}

fn unwrap_term_scalar(val: &Value) -> &Value {
    match val {
        Value::Variant { tag: 1..=7 | 20, payload: Some(inner) } => inner.as_ref(),
        other => other,
    }
}

fn raw_to_term(val: Value) -> Value {
    match val {
        Value::Bool(b) => Value::Variant { tag: 1, payload: Some(Box::new(Value::Bool(b))) },
        Value::I64(v) => Value::Variant { tag: 2, payload: Some(Box::new(Value::I64(v))) },
        Value::U64(v) => Value::Variant { tag: 3, payload: Some(Box::new(Value::U64(v))) },
        Value::Float(FloatValue::F64(bits)) => Value::Variant { tag: 4, payload: Some(Box::new(Value::Float(FloatValue::F64(bits)))) },
        Value::Atom(a) => Value::Variant { tag: 5, payload: Some(Box::new(Value::Atom(a))) },
        Value::Text(s) => Value::Variant { tag: 6, payload: Some(Box::new(Value::Text(s))) },
        Value::Bytes(b) => Value::Variant { tag: 7, payload: Some(Box::new(Value::Bytes(b))) },
        Value::Char(c) => Value::Variant { tag: 20, payload: Some(Box::new(Value::Char(c))) },
        other => other,
    }
}

fn versioned_row_to_value(
    schema: &RowSchema,
    ver: u64,
    row: &RowPayload,
    term_shape: Option<&ValueShape>,
) -> Result<Value, String> {
    let row_val = row_to_value(schema, row, term_shape)?;
    if let Some(ts) = term_shape {
        let ver_term = Value::Variant { tag: 3, payload: Some(Box::new(Value::U64(ver))) };
        let items = vec![box_term_heap(ts, &ver_term)?, box_term_heap(ts, &row_val)?];
        Ok(Value::Variant {
            tag: 9,
            payload: Some(Box::new(Value::Vector { capacity: items.len(), elements: items.into() })),
        })
    } else {
        Ok(Value::Record(vec![Value::U64(ver), row_val]))
    }
}

pub(super) fn value_to_row(schema: &RowSchema, val: &Value) -> Result<RowPayload, String> {
    let decoded_fields: Vec<Value>;
    let fields: &[Value] = match val {
        Value::Record(fields) => fields.as_slice(),
        Value::Variant { tag: 8 | 9, payload: Some(inner) } => {
            if let Value::Vector { elements, .. } = inner.as_ref() {
                let mut out = Vec::with_capacity(elements.len());
                for el in elements.iter() {
                    out.push(unbox_term_heap(el)?);
                }
                decoded_fields = out;
                decoded_fields.as_slice()
            } else {
                return Err("ets row Term container must hold a vector".into());
            }
        }
        single if schema.cols.len() == 1 => std::slice::from_ref(single),
        _ => return Err("ets row must be a struct or tuple matching table schema".into()),
    };
    if fields.len() != schema.cols.len() {
        return Err(format!(
            "ets row has {} columns, expected {}",
            fields.len(),
            schema.cols.len()
        ));
    }

    let mut fixed = [0u64; 8];
    let mut fixed_vec = if schema.fixed_count > 8 {
        Vec::with_capacity(schema.fixed_count)
    } else {
        Vec::new()
    };
    let mut vars = Vec::with_capacity(schema.var_count);

    for (col_idx, (desc, field_val)) in schema.cols.iter().zip(fields.iter()).enumerate() {
        match desc.slot {
            ColSlot::Fixed { slot, kind } => {
                let word = value_to_scalar(kind, field_val)
                    .ok_or_else(|| format!("ets column {col_idx} scalar type mismatch"))?;
                if schema.fixed_count <= 8 {
                    fixed[slot as usize] = word;
                } else {
                    fixed_vec.push(word);
                }
            }
            ColSlot::Var { kind, .. } => {
                let sb = value_to_var(kind, field_val)
                    .ok_or_else(|| format!("ets column {col_idx} var type mismatch"))?;
                vars.push(sb);
            }
        }
    }

    let fixed_slice = if schema.fixed_count <= 8 {
        &fixed[..schema.fixed_count]
    } else {
        &fixed_vec
    };
    RowPayload::build(schema, fixed_slice, &vars).map_err(err_msg)
}

pub(super) fn row_to_value(
    schema: &RowSchema,
    row: &RowPayload,
    term_shape: Option<&ValueShape>,
) -> Result<Value, String> {
    let digest = match term_shape {
        Some(ts) => resolve_term_digest(ts).ok(),
        None => None,
    };
    row_to_value_with_digest(schema, row, term_shape, digest.as_ref())
}

fn row_to_value_with_digest(
    schema: &RowSchema,
    row: &RowPayload,
    term_shape: Option<&ValueShape>,
    digest: Option<&[u8; 16]>,
) -> Result<Value, String> {
    let mut fields = Vec::with_capacity(schema.cols.len());
    for desc in schema.cols.iter() {
        let v = match desc.slot {
            ColSlot::Fixed { slot, kind } => scalar_to_value(kind, row.fixed_at(slot as usize))?,
            ColSlot::Var { slot, kind } => var_to_value(kind, row.var_at(slot as usize))?,
        };
        if let Some(ts) = term_shape {
            let tv = raw_to_term(v);
            let boxed = if let Some(d) = digest {
                box_term_heap_digested(ts, d, &tv)?
            } else {
                box_term_heap(ts, &tv)?
            };
            fields.push(boxed);
        } else {
            fields.push(v);
        }
    }
    if term_shape.is_some() {
        Ok(Value::Variant {
            tag: 9,
            payload: Some(Box::new(Value::Vector {
                capacity: fields.len(),
                elements: fields.into(),
            })),
        })
    } else {
        Ok(Value::Record(fields))
    }
}

fn value_to_scalar(kind: ScalarKind, val: &Value) -> Option<u64> {
    match (kind, unwrap_term_scalar(val)) {
        (ScalarKind::U64, Value::U64(v)) => Some(*v),
        (ScalarKind::I64, Value::I64(v)) => Some(*v as u64),
        (ScalarKind::F64, Value::Float(FloatValue::F64(bits))) => Some(*bits),
        (ScalarKind::Bool, Value::Bool(b)) => Some(u64::from(*b)),
        (ScalarKind::Atom, Value::Atom(a)) => Some(a.raw()),
        (ScalarKind::Char, Value::Char(c)) => Some(*c as u64),
        _ => None,
    }
}

fn scalar_to_value(kind: ScalarKind, word: u64) -> Result<Value, String> {
    Ok(match kind {
        ScalarKind::U64 => Value::U64(word),
        ScalarKind::I64 => Value::I64(word as i64),
        ScalarKind::F64 => Value::Float(FloatValue::F64(word)),
        ScalarKind::Bool => Value::Bool(word != 0),
        ScalarKind::Atom => {
            Value::Atom(AtomId::from_raw(word).ok_or_else(|| "invalid ets atom id".to_string())?)
        }
        ScalarKind::Char => {
            Value::Char(char::from_u32(word as u32).ok_or_else(|| "invalid ets char".to_string())?)
        }
    })
}

const TERM_COL_MAGIC: &[u8; 4] = b"CTRM";

fn value_to_var(kind: VarKind, val: &Value) -> Option<SmallBytes> {
    match kind {
        VarKind::Term => {
            // Preserve exact Term variant (Int/UInt/Float/Bool/Atom/Str/Bin/List/Tuple/Map/Nil/...)
            // while keeping raw Value::Bytes backwards-compatible for direct Rust callers.
            if let Value::Bytes(b) = val {
                return Some(SmallBytes::from_slice(b));
            }
            let term_val = match val {
                Value::Variant { tag: 0..=20, .. } => val.clone(),
                other => raw_to_term(other.clone()),
            };
            let wire = celc_mir::value_wire::encode(default_term_shape(), &term_val).ok()?;
            let mut buf = Vec::with_capacity(TERM_COL_MAGIC.len() + wire.len());
            buf.extend_from_slice(TERM_COL_MAGIC);
            buf.extend_from_slice(&wire);
            Some(SmallBytes::from_slice(&buf))
        }
        VarKind::String => match unwrap_term_scalar(val) {
            Value::Text(s) => Some(SmallBytes::from_slice(s.as_bytes())),
            _ => None,
        },
        VarKind::Binary | VarKind::Encoded => match unwrap_term_scalar(val) {
            Value::Bytes(b) => Some(SmallBytes::from_slice(b)),
            _ => None,
        },
    }
}

fn var_to_value(kind: VarKind, sb: &SmallBytes) -> Result<Value, String> {
    Ok(match kind {
        VarKind::String => {
            let s = std::str::from_utf8(sb.as_slice())
                .map_err(|_| "invalid utf-8 in ets string column".to_string())?;
            Value::Text(s.to_owned())
        }
        VarKind::Term => {
            if let Some(rest) = sb.as_slice().strip_prefix(TERM_COL_MAGIC) {
                celc_mir::value_wire::decode(default_term_shape(), rest).map_err(|e| e.0)?
            } else {
                Value::Bytes(shared_bytes(sb))
            }
        }
        VarKind::Binary | VarKind::Encoded => Value::Bytes(shared_bytes(sb)),
    })
}

fn cell_to_value(
    schema: &RowSchema,
    col: usize,
    cell: CellValue,
    term_shape: Option<&ValueShape>,
) -> Result<Value, String> {
    let desc = schema.col_desc(col).map_err(err_msg)?;
    let raw = match (desc.slot, cell) {
        (ColSlot::Fixed { kind, .. }, CellValue::Scalar(w)) => scalar_to_value(kind, w)?,
        (ColSlot::Var { kind, .. }, CellValue::Bytes(sb)) => var_to_value(kind, &sb)?,
        _ => return Err(format!("ets column {col} cell mismatch")),
    };
    Ok(if term_shape.is_some() { raw_to_term(raw) } else { raw })
}

fn value_to_cell(schema: &RowSchema, col: usize, val: &Value) -> Result<CellValue, String> {
    let desc = schema.col_desc(col).map_err(err_msg)?;
    match desc.slot {
        ColSlot::Fixed { kind, .. } => value_to_scalar(kind, val)
            .map(CellValue::Scalar)
            .ok_or_else(|| format!("ets column {col} scalar type mismatch")),
        ColSlot::Var { kind, .. } => value_to_var(kind, val)
            .map(CellValue::Bytes)
            .ok_or_else(|| format!("ets column {col} var type mismatch")),
    }
}

fn with_key_ref<R>(
    schema: &RowSchema,
    val: &Value,
    f: impl FnOnce(KeyRef<'_>) -> Result<R, String>,
) -> Result<R, String> {
    if matches!(schema.key_kind, KeyKind::SingleTerm { .. }) {
        let encoded = value_to_var(VarKind::Term, val)
            .ok_or_else(|| "ets key type mismatch".to_string())?;
        return f(KeyRef::Term(encoded.as_slice()));
    }
    let decoded_tuple: Vec<Value>;
    let unwrapped_val: &Value = match val {
        Value::Variant { tag: 8 | 9, payload: Some(inner) } => {
            if let Value::Vector { elements, .. } = inner.as_ref() {
                let mut out = Vec::with_capacity(elements.len());
                for el in elements.iter() {
                    out.push(unbox_term_heap(el)?);
                }
                decoded_tuple = out;
                return with_key_ref(schema, &Value::Record(decoded_tuple), f);
            }
            val
        }
        other => unwrap_term_scalar(other),
    };
    match (&schema.key_kind, unwrapped_val) {
        (KeyKind::SingleU64 { .. }, Value::U64(v)) => f(KeyRef::U64(*v)),
        (KeyKind::SingleU64 { .. }, Value::Bool(b)) => f(KeyRef::U64(u64::from(*b))),
        (KeyKind::SingleU64 { .. }, Value::Atom(a)) => f(KeyRef::U64(a.raw())),
        (KeyKind::SingleU64 { .. }, Value::Char(c)) => f(KeyRef::U64(*c as u64)),
        (KeyKind::SingleI64 { .. }, Value::I64(v)) => f(KeyRef::I64(*v)),
        (KeyKind::SingleF64 { .. }, Value::Float(FloatValue::F64(bits))) => {
            f(KeyRef::F64(f64::from_bits(*bits)))
        }
        (KeyKind::SingleBytes { .. }, Value::Text(s)) => f(KeyRef::Bytes(s.as_bytes())),
        (KeyKind::SingleBytes { .. }, Value::Bytes(b)) => f(KeyRef::Bytes(b)),
        (KeyKind::Tuple(descs), Value::Record(items)) if descs.len() == items.len() => {
            let mut term_bufs: Vec<Option<SmallBytes>> = Vec::with_capacity(items.len());
            for (desc, item) in descs.iter().zip(items.iter()) {
                if matches!(desc.slot, ColSlot::Var { kind: VarKind::Term, .. }) {
                    let encoded = value_to_var(VarKind::Term, item)
                        .ok_or_else(|| "ets composite tuple key element type mismatch".to_string())?;
                    term_bufs.push(Some(encoded));
                } else {
                    term_bufs.push(None);
                }
            }
            let mut atoms = Vec::with_capacity(items.len());
            for (idx, (desc, item)) in descs.iter().zip(items.iter()).enumerate() {
                let atom = if let Some(encoded) = term_bufs[idx].as_ref() {
                    KeyAtom::Term(encoded.as_slice())
                } else {
                    match (desc.slot, unwrap_term_scalar(item)) {
                        (ColSlot::Fixed { kind: ScalarKind::I64, .. }, Value::I64(v)) => {
                            KeyAtom::I64(*v)
                        }
                        (ColSlot::Fixed { kind: ScalarKind::F64, .. }, Value::Float(FloatValue::F64(bits))) => {
                            KeyAtom::F64(f64::from_bits(*bits))
                        }
                        (ColSlot::Fixed { kind: ScalarKind::U64, .. }, Value::U64(v)) => KeyAtom::U64(*v),
                        (ColSlot::Fixed { kind: ScalarKind::Bool, .. }, Value::Bool(b)) => KeyAtom::U64(u64::from(*b)),
                        (ColSlot::Fixed { kind: ScalarKind::Atom, .. }, Value::Atom(a)) => KeyAtom::U64(a.raw()),
                        (ColSlot::Fixed { kind: ScalarKind::Char, .. }, Value::Char(c)) => KeyAtom::U64(*c as u64),
                        (ColSlot::Var { .. }, Value::Bytes(b)) => KeyAtom::Bytes(b),
                        (ColSlot::Var { .. }, Value::Text(s)) => KeyAtom::Bytes(s.as_bytes()),
                        _ => return Err("ets composite tuple key element type mismatch".into()),
                    }
                };
                atoms.push(atom);
            }
            f(KeyRef::Tuple(&atoms))
        }
        _ => Err("ets key type mismatch".into()),
    }
}

fn row_vec_to_value(
    schema: &RowSchema,
    rows: Vec<RowPayload>,
    term_shape: Option<&ValueShape>,
) -> Result<Value, String> {
    let mut elements = Vec::with_capacity(rows.len());
    for r in &rows {
        elements.push(row_to_value(schema, r, term_shape)?);
    }
    Ok(Value::Vector { capacity: elements.len(), elements: elements.into() })
}


/// Parse a pushed-down `RowFilter` DSL expression for `select_filter` / `select_count_filter` /
/// `select_delete_filter`.
///
/// Supported syntax:
/// - `"*"` or `"true"` -> `RowFilter::True`
/// - `"<col> <op> <lit>"` where `<col>` is 0-based column index, `<op>` is `==`, `!=`, `<`, `<=`,
///   `>`, `>=`, `^=` (starts_with), and `<lit>` is integer, float, `true`/`false`, or `"string"`.
/// - Conjunction `&&`, disjunction `||`, and negation `!`.
fn split_outside_quotes<'a>(input: &'a str, sep: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<u8> = None;
    let bytes = input.as_bytes();
    let sep_bytes = sep.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if i + sep_bytes.len() <= bytes.len() && &bytes[i..i + sep_bytes.len()] == sep_bytes {
            parts.push(&input[start..i]);
            i += sep_bytes.len();
            start = i;
            continue;
        }
        i += 1;
    }
    parts.push(&input[start..]);
    parts
}

fn split_once_outside_quotes<'a>(input: &'a str, sep: &str) -> Option<(&'a str, &'a str)> {
    let mut quote: Option<u8> = None;
    let bytes = input.as_bytes();
    let sep_bytes = sep.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if i + sep_bytes.len() <= bytes.len() && &bytes[i..i + sep_bytes.len()] == sep_bytes {
            return Some((&input[..i], &input[i + sep_bytes.len()..]));
        }
        i += 1;
    }
    None
}

pub(super) fn parse_row_filter(schema: &RowSchema, spec: &str) -> Result<RowFilter, String> {
    let s = spec.trim();
    if s.is_empty() || s == "*" || s == "true" {
        return Ok(RowFilter::True);
    }
    let or_parts = split_outside_quotes(s, "||");
    if or_parts.len() > 1 {
        let mut parts = Vec::new();
        for part in or_parts {
            parts.push(parse_row_filter(schema, part)?);
        }
        return Ok(RowFilter::Or(parts));
    }
    let and_parts = split_outside_quotes(s, "&&");
    if and_parts.len() > 1 {
        let mut parts = Vec::new();
        for part in and_parts {
            parts.push(parse_row_filter(schema, part)?);
        }
        return Ok(RowFilter::And(parts));
    }
    if let Some(rest) = s.strip_prefix('!') {
        return Ok(RowFilter::Not(Box::new(parse_row_filter(schema, rest)?)));
    }
    let ops = [
        ("==", CmpOp::Eq),
        ("!=", CmpOp::Ne),
        ("<=", CmpOp::Le),
        (">=", CmpOp::Ge),
        ("^=", CmpOp::StartsWith),
        ("<", CmpOp::Lt),
        (">", CmpOp::Gt),
    ];
    for (tok, op) in ops {
        if let Some((lhs, rhs)) = split_once_outside_quotes(s, tok) {
            let col: usize = lhs
                .trim()
                .strip_prefix("col")
                .unwrap_or(lhs.trim())
                .parse()
                .map_err(|_| format!("invalid ets filter column `{lhs}`"))?;
            let desc = schema.col_desc(col).map_err(err_msg)?;
            let val_str = rhs.trim();
            return match desc.slot {
                ColSlot::Fixed { kind, .. } => {
                    let raw = match kind {
                        ScalarKind::U64 | ScalarKind::Atom | ScalarKind::Char => val_str
                            .parse::<u64>()
                            .map_err(|_| format!("invalid u64 literal `{val_str}`"))?,
                        ScalarKind::I64 => val_str
                            .parse::<i64>()
                            .map_err(|_| format!("invalid i64 literal `{val_str}`"))?
                            as u64,
                        ScalarKind::F64 => val_str
                            .parse::<f64>()
                            .map_err(|_| format!("invalid f64 literal `{val_str}`"))?
                            .to_bits(),
                        ScalarKind::Bool => match val_str {
                            "true" | "1" => 1,
                            "false" | "0" => 0,
                            _ => return Err(format!("invalid bool literal `{val_str}`")),
                        },
                    };
                    Ok(RowFilter::ColScalar { col, op, value: raw })
                }
                ColSlot::Var { .. } => {
                    let unquoted = val_str
                        .strip_prefix('"')
                        .and_then(|x| x.strip_suffix('"'))
                        .unwrap_or(val_str);
                    Ok(RowFilter::ColBytes {
                        col,
                        op,
                        value: SmallBytes::from_slice(unquoted.as_bytes()),
                    })
                }
            };
        }
    }
    Err(format!("invalid ets filter expression `{spec}`"))
}

pub(super) fn execute_set(table: &EtsSet, op: &str, args: &mut [Value], expected: Option<&ValueShape>) -> Result<Value, String> {
    let schema = table.schema();
    let term_shape = extract_term_shape(expected);
    match (op, args) {
        ("len", []) => Ok(Value::U64(table.len() as u64)),
        ("used_bytes", []) => Ok(Value::U64(table.approx_bytes() as u64)),
        ("clear" | "delete_all_objects", []) => Ok(Value::U64(table.delete_all_objects() as u64)),
        ("safe_fixtable", [Value::Bool(fix)]) => {
            table.safe_fixtable(*fix);
            Ok(Value::Bool(true))
        }
        ("insert", [row]) => Ok(Value::Bool(table.insert(value_to_row(schema, row)?))),
        ("insert_new", [row]) => Ok(Value::Bool(table.insert_new(value_to_row(schema, row)?))),
        ("insert_many", [Value::Vector { elements, .. }]) => {
            let mut rows = Vec::with_capacity(elements.len());
            for el in elements.iter() {
                rows.push(value_to_row(schema, el)?);
            }
            Ok(Value::U64(table.insert_many(rows) as u64))
        }
        ("lookup", [key]) => with_key_ref(schema, key, |k| {
            match table.lookup(k).map_err(err_msg)? {
                Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
                None => Ok(Value::None),
            }
        }),
        ("lookup_versioned", [key]) => with_key_ref(schema, key, |k| {
            match table.lookup_versioned(k).map_err(err_msg)? {
                Some((ver, r)) => Ok(Value::Some(Box::new(versioned_row_to_value(schema, ver, &r, term_shape)?))),
                None => Ok(Value::None),
            }
        }),
        ("lookup_versioned_typed", [key]) => with_key_ref(schema, key, |k| {
            match table.lookup_versioned_row(k).map_err(err_msg)? {
                Some(vr) => Ok(Value::Some(Box::new(Value::Record(vec![
                    Value::U64(vr.version),
                    row_to_value(schema, &vr.row, term_shape)?,
                ])))),
                None => Ok(Value::None),
            }
        }),
        ("compare_exchange", [Value::U64(expected_version), row]) => {
            let r = value_to_row(schema, row)?;
            Ok(Value::Bool(table.compare_exchange(*expected_version, r)))
        }
        ("member", [key]) => with_key_ref(schema, key, |k| {
            Ok(Value::Bool(table.member(k).map_err(err_msg)?))
        }),
        ("lookup_element", [key, Value::U64(col)]) => with_key_ref(schema, key, |k| {
            let col = *col as usize;
            match table.lookup_element(k, col).map_err(err_msg)? {
                Some(cell) => Ok(Value::Some(Box::new(cell_to_value(schema, col, cell, term_shape)?))),
                None => Ok(Value::None),
            }
        }),
        ("update_element", [key, Value::U64(col), val]) => {
            let col = *col as usize;
            let cell = value_to_cell(schema, col, val)?;
            with_key_ref(schema, key, |k| {
                Ok(Value::Bool(table.update_element(k, col, cell).map_err(err_msg)?))
            })
        }
        ("update_counter", [key, Value::U64(col), Value::I64(delta)]) => {
            let op = CounterOp::add(*col as usize, *delta);
            with_key_ref(schema, key, |k| {
                Ok(Value::I64(table.update_counter(k, op).map_err(err_msg)?))
            })
        }
        (
            "update_counter_capped",
            [key, Value::U64(col), Value::I64(delta), Value::I64(thresh), Value::I64(set_val)],
        ) => {
            let op = CounterOp::with_threshold(*col as usize, *delta, *thresh, *set_val);
            with_key_ref(schema, key, |k| {
                Ok(Value::I64(table.update_counter(k, op).map_err(err_msg)?))
            })
        }
        ("update_counter_default", [key, Value::U64(col), Value::I64(delta), default_row]) => {
            let op = CounterOp::add(*col as usize, *delta);
            let def = value_to_row(schema, default_row)?;
            with_key_ref(schema, key, |k| {
                let out = table.update_counters_default(k, &[op], Some(def)).map_err(err_msg)?;
                Ok(Value::I64(out[0]))
            })
        }
        ("take", [key]) => with_key_ref(schema, key, |k| {
            match table.take(k).map_err(err_msg)? {
                Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
                None => Ok(Value::None),
            }
        }),
        ("delete", [key]) => with_key_ref(schema, key, |k| {
            Ok(Value::Bool(table.delete(k).map_err(err_msg)?))
        }),
        ("delete_object", [row]) => Ok(Value::Bool(table.delete_object(&value_to_row(schema, row)?))),
        ("insert_u64_4", [Value::U64(c0), Value::U64(c1), Value::U64(c2), Value::U64(c3)]) => {
            if !table.is_u64_4_schema() {
                return Err("ets insert_u64_4 requires a 4-column u64/i64 fixed scalar schema".into());
            }
            Ok(Value::Bool(table.insert(RowPayload::from_inline_fixed([*c0, *c1, *c2, *c3]))))
        }
        ("lookup_element_u64", [Value::U64(key), Value::U64(col)]) => {
            let col = *col as usize;
            match table.lookup_element(KeyRef::U64(*key), col).map_err(err_msg)? {
                Some(CellValue::Scalar(v)) => Ok(Value::Some(Box::new(Value::U64(v)))),
                Some(_) => Err(format!("ets column {col} is not a scalar")),
                None => Ok(Value::None),
            }
        }
        ("update_counter_u64", [Value::U64(key), Value::U64(col), Value::I64(delta)]) => {
            let next = table
                .update_counter(KeyRef::U64(*key), CounterOp::add(*col as usize, *delta))
                .map_err(err_msg)?;
            Ok(Value::I64(next))
        }
        ("update_element_u64", [Value::U64(key), Value::U64(col), Value::U64(val)]) => {
            let col_idx = *col as usize;
            if !table.is_u64_scalar_col(col_idx) {
                return Err(format!("ets column {col_idx} is not a u64/i64 scalar"));
            }
            let ok = table
                .update_element(KeyRef::U64(*key), col_idx, CellValue::Scalar(*val))
                .map_err(err_msg)?;
            Ok(Value::Bool(ok))
        }
        ("member_u64", [Value::U64(key)]) => {
            Ok(Value::Bool(table.member(KeyRef::U64(*key)).map_err(err_msg)?))
        }
        ("delete_u64", [Value::U64(key)]) => {
            Ok(Value::Bool(table.delete(KeyRef::U64(*key)).map_err(err_msg)?))
        }
        ("select_filter", [Value::Text(spec), Value::U64(limit)]) => {
            let filter = parse_row_filter(schema, spec)?;
            row_vec_to_value(schema, table.select(&filter, *limit as usize), term_shape)
        }
        ("select_filter_page", [Value::Text(spec), Value::U64(limit), Value::U64(cursor)]) => {
            let filter = parse_row_filter(schema, spec)?;
            select_page_to_value(schema, table.select_page(&filter, *limit as usize, *cursor), term_shape)
        }
        ("select_count_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_count(&filter) as u64))
        }
        ("select_delete_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_delete(&filter) as u64))
        }
        ("tab2list", []) => row_vec_to_value(schema, table.tab2list(), term_shape),
        _ => Err(format!("invalid ets set operation `{op}`")),
    }
}

pub(super) fn execute_ordered_set(
    table: &EtsOrderedSet,
    op: &str,
    args: &mut [Value],
    expected: Option<&ValueShape>,
) -> Result<Value, String> {
    let schema = table.schema();
    let term_shape = extract_term_shape(expected);
    match (op, args) {
        ("len", []) => Ok(Value::U64(table.len() as u64)),
        ("used_bytes", []) => Ok(Value::U64(table.approx_bytes() as u64)),
        ("clear" | "delete_all_objects", []) => Ok(Value::U64(table.delete_all_objects() as u64)),
        ("safe_fixtable", [Value::Bool(fix)]) => {
            table.safe_fixtable(*fix);
            Ok(Value::Bool(true))
        }
        ("insert", [row]) => Ok(Value::Bool(table.insert(value_to_row(schema, row)?))),
        ("insert_new", [row]) => Ok(Value::Bool(table.insert_new(value_to_row(schema, row)?))),
        ("insert_many", [Value::Vector { elements, .. }]) => {
            let mut rows = Vec::with_capacity(elements.len());
            for el in elements.iter() {
                rows.push(value_to_row(schema, el)?);
            }
            Ok(Value::U64(table.insert_many(rows) as u64))
        }
        ("lookup", [key]) => with_key_ref(schema, key, |k| match table.lookup(k) {
            Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
            None => Ok(Value::None),
        }),
        ("lookup_versioned", [key]) => with_key_ref(schema, key, |k| match table.lookup_versioned(k) {
            Some((ver, r)) => Ok(Value::Some(Box::new(versioned_row_to_value(schema, ver, &r, term_shape)?))),
            None => Ok(Value::None),
        }),
        ("lookup_versioned_typed", [key]) => with_key_ref(schema, key, |k| match table.lookup_versioned_row(k) {
            Some(vr) => Ok(Value::Some(Box::new(Value::Record(vec![
                Value::U64(vr.version),
                row_to_value(schema, &vr.row, term_shape)?,
            ])))),
            None => Ok(Value::None),
        }),
        ("compare_exchange", [Value::U64(expected_version), row]) => {
            let r = value_to_row(schema, row)?;
            Ok(Value::Bool(table.compare_exchange(*expected_version, r)))
        }
        ("member", [key]) => with_key_ref(schema, key, |k| Ok(Value::Bool(table.member(k)))),
        ("lookup_element", [key, Value::U64(col)]) => with_key_ref(schema, key, |k| {
            let col = *col as usize;
            match table.lookup_element(k, col).map_err(err_msg)? {
                Some(cell) => Ok(Value::Some(Box::new(cell_to_value(schema, col, cell, term_shape)?))),
                None => Ok(Value::None),
            }
        }),
        ("update_element", [key, Value::U64(col), val]) => {
            let col = *col as usize;
            let cell = value_to_cell(schema, col, val)?;
            with_key_ref(schema, key, |k| {
                Ok(Value::Bool(table.update_element(k, col, cell).map_err(err_msg)?))
            })
        }
        ("update_counter", [key, Value::U64(col), Value::I64(delta)]) => {
            let op = CounterOp::add(*col as usize, *delta);
            with_key_ref(schema, key, |k| {
                Ok(Value::I64(table.update_counter(k, op).map_err(err_msg)?))
            })
        }
        (
            "update_counter_capped",
            [key, Value::U64(col), Value::I64(delta), Value::I64(thresh), Value::I64(set_val)],
        ) => {
            let op = CounterOp::with_threshold(*col as usize, *delta, *thresh, *set_val);
            with_key_ref(schema, key, |k| {
                Ok(Value::I64(table.update_counter(k, op).map_err(err_msg)?))
            })
        }
        ("update_counter_default", [key, Value::U64(col), Value::I64(delta), default_row]) => {
            let op = CounterOp::add(*col as usize, *delta);
            let def = value_to_row(schema, default_row)?;
            with_key_ref(schema, key, |k| {
                let out = table.update_counters_default(k, &[op], Some(def)).map_err(err_msg)?;
                Ok(Value::I64(out[0]))
            })
        }
        ("take", [key]) => with_key_ref(schema, key, |k| match table.take(k) {
            Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
            None => Ok(Value::None),
        }),
        ("delete", [key]) => with_key_ref(schema, key, |k| Ok(Value::Bool(table.delete(k)))),
        ("delete_object", [row]) => Ok(Value::Bool(table.delete_object(&value_to_row(schema, row)?))),
        ("first", []) => match table.first() {
            Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
            None => Ok(Value::None),
        },
        ("last", []) => match table.last() {
            Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
            None => Ok(Value::None),
        },
        ("next", [key]) => with_key_ref(schema, key, |k| match table.next(k) {
            Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
            None => Ok(Value::None),
        }),
        ("prev", [key]) => with_key_ref(schema, key, |k| match table.prev(k) {
            Some(r) => Ok(Value::Some(Box::new(row_to_value(schema, &r, term_shape)?))),
            None => Ok(Value::None),
        }),
        ("range", [start, end, Value::U64(limit)]) => with_key_ref(schema, start, |s| {
            with_key_ref(schema, end, |e| {
                row_vec_to_value(schema, table.range(s, e, *limit as usize), term_shape)
            })
        }),
        ("remove_range", [start, end]) => with_key_ref(schema, start, |s| {
            with_key_ref(schema, end, |e| Ok(Value::U64(table.remove_range(s, e) as u64)))
        }),
        ("insert_u64_4", [Value::U64(c0), Value::U64(c1), Value::U64(c2), Value::U64(c3)]) => {
            if schema.var_count != 0
                || schema.fixed_count != 4
                || !schema.cols.iter().all(|c| matches!(c.slot, ColSlot::Fixed { kind: ScalarKind::U64 | ScalarKind::I64, .. }))
            {
                return Err("ets insert_u64_4 requires a 4-column u64/i64 fixed scalar schema".into());
            }
            Ok(Value::Bool(table.insert(RowPayload::from_inline_fixed([*c0, *c1, *c2, *c3]))))
        }
        ("lookup_element_u64", [Value::U64(key), Value::U64(col)]) => {
            let col = *col as usize;
            match table.lookup_element(KeyRef::U64(*key), col).map_err(err_msg)? {
                Some(CellValue::Scalar(v)) => Ok(Value::Some(Box::new(Value::U64(v)))),
                Some(_) => Err(format!("ets column {col} is not a scalar")),
                None => Ok(Value::None),
            }
        }
        ("update_counter_u64", [Value::U64(key), Value::U64(col), Value::I64(delta)]) => {
            let next = table
                .update_counter(KeyRef::U64(*key), CounterOp::add(*col as usize, *delta))
                .map_err(err_msg)?;
            Ok(Value::I64(next))
        }
        ("update_element_u64", [Value::U64(key), Value::U64(col), Value::U64(val)]) => {
            let col_idx = *col as usize;
            if !matches!(
                schema.cols.get(col_idx).map(|c| c.slot),
                Some(ColSlot::Fixed { kind: ScalarKind::U64 | ScalarKind::I64, .. })
            ) {
                return Err(format!("ets column {col_idx} is not a u64/i64 scalar"));
            }
            let ok = table
                .update_element(KeyRef::U64(*key), col_idx, CellValue::Scalar(*val))
                .map_err(err_msg)?;
            Ok(Value::Bool(ok))
        }
        ("member_u64", [Value::U64(key)]) => Ok(Value::Bool(table.member(KeyRef::U64(*key)))),
        ("delete_u64", [Value::U64(key)]) => Ok(Value::Bool(table.delete(KeyRef::U64(*key)))),
        ("select_filter", [Value::Text(spec), Value::U64(limit)]) => {
            let filter = parse_row_filter(schema, spec)?;
            row_vec_to_value(schema, table.select(&filter, *limit as usize), term_shape)
        }
        ("select_filter_page", [Value::Text(spec), Value::U64(limit), Value::U64(cursor)]) => {
            let filter = parse_row_filter(schema, spec)?;
            select_page_to_value(schema, table.select_page(&filter, *limit as usize, *cursor), term_shape)
        }
        ("select_count_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_count(&filter) as u64))
        }
        ("select_delete_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_delete(&filter) as u64))
        }
        ("tab2list", []) => row_vec_to_value(schema, table.tab2list(), term_shape),
        _ => Err(format!("invalid ets ordered_set operation `{op}`")),
    }
}

fn expects_option_result(expected: Option<&ValueShape>) -> bool {
    matches!(expected, Some(ValueShape::Result(ok, _)) if matches!(ok.as_ref(), ValueShape::Option(_)))
}

fn expects_bool_result(expected: Option<&ValueShape>) -> bool {
    matches!(expected, Some(ValueShape::Result(ok, _)) if **ok == ValueShape::Bool)
}

fn bag_rows_to_value(
    schema: &RowSchema,
    rows: Vec<RowPayload>,
    expected: Option<&ValueShape>,
    term_shape: Option<&ValueShape>,
) -> Result<Value, String> {
    if expects_option_result(expected) {
        if rows.is_empty() {
            return Ok(Value::None);
        }
        let ts = term_shape.unwrap_or_else(|| default_term_shape());
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let rv = row_to_value(schema, &row, Some(ts))?;
            items.push(box_term_heap(ts, &rv)?);
        }
        return Ok(Value::Some(Box::new(Value::Variant {
            tag: 8,
            payload: Some(Box::new(Value::Vector {
                capacity: items.len(),
                elements: items.into(),
            })),
        })));
    }
    row_vec_to_value(schema, rows, term_shape)
}

fn bag_cells_to_value(
    schema: &RowSchema,
    col: usize,
    cells: Vec<CellValue>,
    expected: Option<&ValueShape>,
    term_shape: Option<&ValueShape>,
) -> Result<Value, String> {
    if expects_option_result(expected) {
        if cells.is_empty() {
            return Ok(Value::None);
        }
        let ts = term_shape.unwrap_or_else(|| default_term_shape());
        let mut items = Vec::with_capacity(cells.len());
        for c in cells {
            let cv = cell_to_value(schema, col, c, Some(ts))?;
            items.push(box_term_heap(ts, &cv)?);
        }
        return Ok(Value::Some(Box::new(Value::Variant {
            tag: 8,
            payload: Some(Box::new(Value::Vector {
                capacity: items.len(),
                elements: items.into(),
            })),
        })));
    }
    let mut elements = Vec::with_capacity(cells.len());
    for c in cells {
        elements.push(cell_to_value(schema, col, c, term_shape)?);
    }
    Ok(Value::Vector { capacity: elements.len(), elements: elements.into() })
}

pub(super) fn execute_bag(table: &EtsBag, op: &str, args: &mut [Value], expected: Option<&ValueShape>) -> Result<Value, String> {
    let schema = table.schema();
    let term_shape = extract_term_shape(expected);
    match (op, args) {
        ("len", []) => Ok(Value::U64(table.len() as u64)),
        ("used_bytes", []) => Ok(Value::U64(table.approx_bytes() as u64)),
        ("clear" | "delete_all_objects", []) => Ok(Value::U64(table.delete_all_objects() as u64)),
        ("safe_fixtable", [Value::Bool(fix)]) => {
            table.safe_fixtable(*fix);
            Ok(Value::Bool(true))
        }
        ("insert", [row]) => Ok(Value::Bool(table.insert(value_to_row(schema, row)?))),
        ("insert_new", [row]) => Ok(Value::Bool(table.insert_new(value_to_row(schema, row)?))),
        ("insert_many", [Value::Vector { elements, .. }]) => {
            let mut rows = Vec::with_capacity(elements.len());
            for el in elements.iter() {
                rows.push(value_to_row(schema, el)?);
            }
            Ok(Value::U64(table.insert_many(rows) as u64))
        }
        ("lookup", [key]) => with_key_ref(schema, key, |k| {
            bag_rows_to_value(schema, table.lookup(k).map_err(err_msg)?, expected, term_shape)
        }),
        ("lookup_element", [key, Value::U64(col)]) => with_key_ref(schema, key, |k| {
            let col = *col as usize;
            let cells = table.lookup_element(k, col).map_err(err_msg)?;
            bag_cells_to_value(schema, col, cells, expected, term_shape)
        }),
        ("member", [key]) => with_key_ref(schema, key, |k| {
            Ok(Value::Bool(table.member(k).map_err(err_msg)?))
        }),
        ("count", [key]) => with_key_ref(schema, key, |k| {
            Ok(Value::U64(table.count(k).map_err(err_msg)? as u64))
        }),
        ("take", [key]) => with_key_ref(schema, key, |k| {
            bag_rows_to_value(schema, table.take(k).map_err(err_msg)?, expected, term_shape)
        }),
        ("delete", [key]) => with_key_ref(schema, key, |k| {
            let removed = table.delete(k).map_err(err_msg)?;
            if expects_bool_result(expected) {
                Ok(Value::Bool(removed > 0))
            } else {
                Ok(Value::U64(removed as u64))
            }
        }),
        ("delete_object", [row]) => Ok(Value::Bool(table.delete_object(&value_to_row(schema, row)?))),
        ("select_filter", [Value::Text(spec), Value::U64(limit)]) => {
            let filter = parse_row_filter(schema, spec)?;
            row_vec_to_value(schema, table.select(&filter, *limit as usize), term_shape)
        }
        ("select_filter_page", [Value::Text(spec), Value::U64(limit), Value::U64(cursor)]) => {
            let filter = parse_row_filter(schema, spec)?;
            select_page_to_value(schema, table.select_page(&filter, *limit as usize, *cursor), term_shape)
        }
        ("select_count_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_count(&filter) as u64))
        }
        ("select_delete_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_delete(&filter) as u64))
        }
        ("tab2list", []) => row_vec_to_value(schema, table.tab2list(), term_shape),
        _ => Err(format!("invalid ets bag operation `{op}`")),
    }
}

pub(super) fn execute_duplicate_bag(
    table: &EtsDuplicateBag,
    op: &str,
    args: &mut [Value],
    expected: Option<&ValueShape>,
) -> Result<Value, String> {
    let schema = table.schema();
    let term_shape = extract_term_shape(expected);
    match (op, args) {
        ("len", []) => Ok(Value::U64(table.len() as u64)),
        ("used_bytes", []) => Ok(Value::U64(table.approx_bytes() as u64)),
        ("clear" | "delete_all_objects", []) => Ok(Value::U64(table.delete_all_objects() as u64)),
        ("safe_fixtable", [Value::Bool(fix)]) => {
            table.safe_fixtable(*fix);
            Ok(Value::Bool(true))
        }
        ("insert", [row]) => Ok(Value::Bool(table.insert(value_to_row(schema, row)?))),
        ("insert_new", [row]) => Ok(Value::Bool(table.insert_new(value_to_row(schema, row)?))),
        ("insert_many", [Value::Vector { elements, .. }]) => {
            let mut rows = Vec::with_capacity(elements.len());
            for el in elements.iter() {
                rows.push(value_to_row(schema, el)?);
            }
            Ok(Value::U64(table.insert_many(rows) as u64))
        }
        ("lookup", [key]) => with_key_ref(schema, key, |k| {
            bag_rows_to_value(schema, table.lookup(k).map_err(err_msg)?, expected, term_shape)
        }),
        ("lookup_element", [key, Value::U64(col)]) => with_key_ref(schema, key, |k| {
            let col = *col as usize;
            let cells = table.lookup_element(k, col).map_err(err_msg)?;
            bag_cells_to_value(schema, col, cells, expected, term_shape)
        }),
        ("member", [key]) => with_key_ref(schema, key, |k| {
            Ok(Value::Bool(table.member(k).map_err(err_msg)?))
        }),
        ("count", [key]) => with_key_ref(schema, key, |k| {
            Ok(Value::U64(table.count(k).map_err(err_msg)? as u64))
        }),
        ("take", [key]) => with_key_ref(schema, key, |k| {
            bag_rows_to_value(schema, table.take(k).map_err(err_msg)?, expected, term_shape)
        }),
        ("delete", [key]) => with_key_ref(schema, key, |k| {
            let removed = table.delete(k).map_err(err_msg)?;
            if expects_bool_result(expected) {
                Ok(Value::Bool(removed > 0))
            } else {
                Ok(Value::U64(removed as u64))
            }
        }),
        ("delete_object", [row]) => {
            let removed = table.delete_object(&value_to_row(schema, row)?);
            if expects_bool_result(expected) {
                Ok(Value::Bool(removed > 0))
            } else {
                Ok(Value::U64(removed as u64))
            }
        }
        ("select_filter", [Value::Text(spec), Value::U64(limit)]) => {
            let filter = parse_row_filter(schema, spec)?;
            row_vec_to_value(schema, table.select(&filter, *limit as usize), term_shape)
        }
        ("select_filter_page", [Value::Text(spec), Value::U64(limit), Value::U64(cursor)]) => {
            let filter = parse_row_filter(schema, spec)?;
            select_page_to_value(schema, table.select_page(&filter, *limit as usize, *cursor), term_shape)
        }
        ("select_count_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_count(&filter) as u64))
        }
        ("select_delete_filter", [Value::Text(spec)]) => {
            let filter = parse_row_filter(schema, spec)?;
            Ok(Value::U64(table.select_delete(&filter) as u64))
        }
        ("tab2list", []) => row_vec_to_value(schema, table.tab2list(), term_shape),
        _ => Err(format!("invalid ets duplicate_bag operation `{op}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Action, Registry};
    use celc_mir::sum_layout::Value;
    use std::sync::Weak;

    fn exec(reg: &Registry, owner: u64, op: &str, mut args: Vec<Value>) -> Value {
        let mut owns = false;
        match reg.execute(owner, &Weak::new(), "ets", op, &mut args, &mut owns).unwrap() {
            Action::Reply(v) => v,
            _ => panic!("unexpected async wait in ets test"),
        }
    }

    #[test]
    fn field_index_syntax_folds_at_compile_time_in_mir() {
        use crate::eval::{Engine, Options, Program};
        let source = r#"
            struct Player { id: u64, score: i64, kills: u64, name: String }
            check(): u64 ->
                return #Player.id * 1000 + #Player.score * 100 + #Player.kills * 10 + #Player.name
            .
        "#;
        let ast = celc_parser::parse(source).expect("parse #Player.field");
        let mir = celc_mir::nested::lower(&ast).expect("lower #Player.field");
        let program = Program::new(mir).expect("program");
        let mir_res = program
            .run_with_engine("check", &[], Options::default(), Engine::Mir)
            .reply.expect("eval check mir");
        let jit_res = program
            .run_with_engine("check", &[], Options::default(), Engine::CraneliftJit)
            .reply.expect("eval check jit");
        assert_eq!(mir_res, Value::U64(100 + 2 * 10 + 3));
        assert_eq!(jit_res, Value::U64(100 + 2 * 10 + 3));
    }

    #[test]
    fn registry_ets_all_four_tables_end_to_end() {
        let reg = Registry::default();
        let owner = 1u64;

        // 1. EtsSet: struct Player { id: u64, score: i64, kills: u64, name: String }
        let Value::U64(set_id) = exec(&reg, owner, "new_set", vec![
            Value::Text("u64,i64,u64,string".into()),
            Value::U64(0),
        ]) else { panic!("expected table id") };

        let p1 = Value::Record(vec![
            Value::U64(42),
            Value::I64(100),
            Value::U64(3),
            Value::Text("alice".into()),
        ]);
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(set_id), p1.clone()]), Value::Bool(true));
        assert_eq!(
            exec(&reg, owner, "lookup", vec![Value::U64(set_id), Value::U64(42)]),
            Value::Some(Box::new(p1))
        );
        assert_eq!(
            exec(&reg, owner, "lookup_element", vec![Value::U64(set_id), Value::U64(42), Value::U64(3)]),
            Value::Some(Box::new(Value::Text("alice".into())))
        );
        assert_eq!(
            exec(&reg, owner, "update_counter", vec![Value::U64(set_id), Value::U64(42), Value::U64(1), Value::I64(25)]),
            Value::I64(125)
        );
        assert_eq!(
            exec(&reg, owner, "update_element", vec![Value::U64(set_id), Value::U64(42), Value::U64(3), Value::Text("alice_v2".into())]),
            Value::Bool(true)
        );
        let taken = exec(&reg, owner, "take", vec![Value::U64(set_id), Value::U64(42)]);
        assert_eq!(
            taken,
            Value::Some(Box::new(Value::Record(vec![
                Value::U64(42),
                Value::I64(125),
                Value::U64(3),
                Value::Text("alice_v2".into()),
            ])))
        );
        assert_eq!(exec(&reg, owner, "len", vec![Value::U64(set_id)]), Value::U64(0));

        // 2. EtsOrderedSet with composite tuple key {room: u64, ts: i64, msg: string}
        let Value::U64(ord_id) = exec(&reg, owner, "new_tuple_key", vec![
            Value::Text("ordered_set".into()),
            Value::Text("u64,i64,string".into()),
            Value::Vector { elements: vec![Value::U64(0), Value::U64(1)].into(), capacity: 2 },
        ]) else { panic!("expected ord id") };
        for ts in [20i64, -5, 10] {
            exec(&reg, owner, "insert", vec![
                Value::U64(ord_id),
                Value::Record(vec![Value::U64(7), Value::I64(ts), Value::Text(format!("m{ts}"))]),
            ]);
        }
        let Value::Vector { elements, .. } = exec(&reg, owner, "range", vec![
            Value::U64(ord_id),
            Value::Record(vec![Value::U64(7), Value::I64(-10)]),
            Value::Record(vec![Value::U64(7), Value::I64(15)]),
            Value::U64(10),
        ]) else { panic!("expected vector") };
        assert_eq!(elements.len(), 2);

        // 3. EtsBag & EtsDuplicateBag
        let Value::U64(bag_id) = exec(&reg, owner, "new_bag", vec![
            Value::Text("u64,u64".into()),
            Value::U64(0),
        ]) else { panic!("expected bag id") };
        let Value::U64(dbag_id) = exec(&reg, owner, "new_duplicate_bag", vec![
            Value::Text("u64,u64".into()),
            Value::U64(0),
        ]) else { panic!("expected dbag id") };
        let pair = Value::Record(vec![Value::U64(1), Value::U64(99)]);
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(bag_id), pair.clone()]), Value::Bool(true));
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(bag_id), pair.clone()]), Value::Bool(false));
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(dbag_id), pair.clone()]), Value::Bool(true));
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(dbag_id), pair]), Value::Bool(true));
        assert_eq!(exec(&reg, owner, "count", vec![Value::U64(bag_id), Value::U64(1)]), Value::U64(1));
        assert_eq!(exec(&reg, owner, "count", vec![Value::U64(dbag_id), Value::U64(1)]), Value::U64(2));
    }

    #[test]
    fn ets_u64_fast_path_and_pushed_down_select_filters() {
        let reg = Registry::default();
        let owner = 1u64;
        let Value::U64(set_id) = exec(&reg, owner, "new_set", vec![
            Value::Text("u64,i64,u64,string".into()),
            Value::U64(0),
        ]) else { panic!("expected table id") };

        for i in 1u64..=10 {
            let row = Value::Record(vec![
                Value::U64(i),
                Value::I64((i as i64) * 100),
                Value::U64(i % 3),
                Value::Text(if i % 2 == 0 { format!("vip_{i}") } else { format!("usr_{i}") }),
            ]);
            assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(set_id), row]), Value::Bool(true));
        }

        // u64 register fast path ops
        assert_eq!(exec(&reg, owner, "member_u64", vec![Value::U64(set_id), Value::U64(5)]), Value::Bool(true));
        assert_eq!(
            exec(&reg, owner, "update_counter_u64", vec![Value::U64(set_id), Value::U64(5), Value::U64(1), Value::I64(55)]),
            Value::I64(555)
        );
        assert_eq!(
            exec(&reg, owner, "lookup_element_u64", vec![Value::U64(set_id), Value::U64(5), Value::U64(1)]),
            Value::Some(Box::new(Value::U64(555)))
        );
        assert_eq!(
            exec(&reg, owner, "update_element_u64", vec![Value::U64(set_id), Value::U64(5), Value::U64(2), Value::U64(9)]),
            Value::Bool(true)
        );

        // Pushed-down filter DSL: score > 500 && name ^= "vip_" -> keys 6, 8, 10 (3 rows)
        assert_eq!(
            exec(&reg, owner, "select_count_filter", vec![Value::U64(set_id), Value::Text(r#"1 > 500 && 3 ^= "vip_""#.into())]),
            Value::U64(3)
        );
        let Value::Vector { elements, .. } = exec(&reg, owner, "select_filter", vec![
            Value::U64(set_id),
            Value::Text(r#"1 > 500 && 3 ^= "vip_""#.into()),
            Value::U64(2),
        ]) else { panic!("expected vec") };
        assert_eq!(elements.len(), 2);

        // Pushed-down delete: delete rows with score <= 300 -> keys 1, 2, 3 (3 rows)
        assert_eq!(
            exec(&reg, owner, "select_delete_filter", vec![Value::U64(set_id), Value::Text("1 <= 300".into())]),
            Value::U64(3)
        );
        assert_eq!(exec(&reg, owner, "len", vec![Value::U64(set_id)]), Value::U64(7));
        assert_eq!(exec(&reg, owner, "delete_u64", vec![Value::U64(set_id), Value::U64(5)]), Value::Bool(true));
        assert_eq!(exec(&reg, owner, "len", vec![Value::U64(set_id)]), Value::U64(6));
    }

    #[test]
    fn ets_insert_u64_4_rejects_mismatched_schema_and_supports_versioned_cas() {
        let reg = Registry::default();
        let owner = 1u64;

        // #7: var-key or non-4-fixed schema must be rejected by insert_u64_4 (both bridge & slot fast path)
        let Value::U64(str_key_set) = exec(&reg, owner, "new_set", vec![
            Value::Text("string,u64".into()),
            Value::U64(0),
        ]) else { panic!("expected table id") };
        let mut owns = false;
        let err = reg.execute(
            owner,
            &std::sync::Weak::new(),
            "ets",
            "insert_u64_4",
            &mut [
                Value::U64(str_key_set),
                Value::U64(1),
                Value::U64(2),
                Value::U64(3),
                Value::U64(4),
            ],
            &mut owns,
        );
        assert!(err.is_err(), "insert_u64_4 must reject non-4-fixed / var-key schema");

        let Value::U64(two_col_set) = exec(&reg, owner, "new_set", vec![
            Value::Text("u64,u64".into()),
            Value::U64(0),
        ]) else { panic!("expected table id") };
        let err2 = reg.execute(
            owner,
            &std::sync::Weak::new(),
            "ets",
            "insert_u64_4",
            &mut [
                Value::U64(two_col_set),
                Value::U64(1),
                Value::U64(2),
                Value::U64(3),
                Value::U64(4),
            ],
            &mut owns,
        );
        assert!(err2.is_err(), "insert_u64_4 must reject 2-column schema");

        // #8: lookup_versioned + compare_exchange on both EtsSet and EtsOrderedSet
        for ctor in ["new_set", "new_ordered_set"] {
            let Value::U64(tid) = exec(&reg, owner, ctor, vec![
                Value::Text("u64,i64".into()),
                Value::U64(0),
            ]) else { panic!("expected table id") };
            let r1 = Value::Record(vec![Value::U64(42), Value::I64(10)]);
            assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(tid), r1.clone()]), Value::Bool(true));

            let Value::Some(boxed) = exec(&reg, owner, "lookup_versioned", vec![Value::U64(tid), Value::U64(42)])
            else { panic!("expected Some((ver, row)) for {ctor}") };
            let Value::Record(parts) = *boxed else { panic!("expected tuple (ver, row)") };
            assert_eq!(parts.len(), 2);
            let Value::U64(ver1) = parts[0] else { panic!("expected u64 version") };
            assert_eq!(parts[1], r1);
            assert!(ver1 >= 1);

            let r2 = Value::Record(vec![Value::U64(42), Value::I64(99)]);
            assert_eq!(
                exec(&reg, owner, "compare_exchange", vec![Value::U64(tid), Value::U64(ver1), r2.clone()]),
                Value::Bool(true)
            );
            // Stale version must fail
            assert_eq!(
                exec(&reg, owner, "compare_exchange", vec![Value::U64(tid), Value::U64(ver1), r1]),
                Value::Bool(false)
            );
            assert_eq!(
                exec(&reg, owner, "lookup", vec![Value::U64(tid), Value::U64(42)]),
                Value::Some(Box::new(r2))
            );
        }
    }

    #[test]
    fn lookup_versioned_typed_and_select_filter_page_work_across_tables() {
        let reg = Registry::default();
        let owner = 9u64;
        for ctor in ["new_set", "new_ordered_set"] {
            let Value::U64(tid) = exec(&reg, owner, ctor, vec![
                Value::Text("u64,u64".into()),
                Value::U64(0),
            ]) else { panic!("expected table id") };
            for i in 1u64..=10 {
                let row = Value::Record(vec![Value::U64(i), Value::U64(i * 10)]);
                assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(tid), row]), Value::Bool(true));
            }
            let Value::Some(boxed) = exec(&reg, owner, "lookup_versioned_typed", vec![Value::U64(tid), Value::U64(5)])
            else { panic!("expected Some({{ver, row}})") };
            let Value::Record(parts) = *boxed else { panic!("expected tuple") };
            assert!(matches!(parts[0], Value::U64(v) if v >= 1));
            assert_eq!(parts[1], Value::Record(vec![Value::U64(5), Value::U64(50)]));

            let mut total = 0usize;
            let mut cursor = 0u64;
            loop {
                let Value::Record(page) = exec(&reg, owner, "select_filter_page", vec![
                    Value::U64(tid),
                    Value::Text("col1 >= 40".into()),
                    Value::U64(3),
                    Value::U64(cursor),
                ]) else { panic!("expected page record") };
                let Value::Vector { elements, .. } = &page[0] else { panic!("expected rows vec") };
                total += elements.len();
                match &page[1] {
                    Value::Some(next) => {
                        let Value::U64(c) = **next else { panic!("expected u64 cursor") };
                        cursor = c;
                    }
                    Value::None => break,
                    other => panic!("unexpected continuation: {other:?}"),
                }
            }
            assert_eq!(total, 7);
        }
    }

    #[test]
    fn bag_stdlib_return_shapes_and_dynamic_term_column_preserve_types() {
        let reg = Registry::default();
        let owner = 1u64;
        use celc_mir::sum_layout::ValueShape;
        let term_shape = super::default_term_shape().clone();
        let opt_term_res = ValueShape::Result(
            Box::new(ValueShape::Option(Box::new(term_shape.clone()))),
            Box::new(ValueShape::HeapText),
        );
        let bool_res = ValueShape::Result(Box::new(ValueShape::Bool), Box::new(ValueShape::HeapText));

        // 1. Dynamic Term column preserves Str, Int, Bool variants without degrading to Bytes
        let set_id = match exec(&reg, owner, "new_set", vec![Value::Text("u64,Term".into()), Value::U64(0)]) {
            Value::U64(id) => id,
            other => panic!("expected u64, got {other:?}"),
        };
        let str_term = Value::Variant { tag: 6, payload: Some(Box::new(Value::Text("hello".into()))) };
        let int_term = Value::Variant { tag: 2, payload: Some(Box::new(Value::I64(-42))) };
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(set_id), Value::Record(vec![Value::U64(1), str_term.clone()])]), Value::Bool(true));
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(set_id), Value::Record(vec![Value::U64(2), int_term.clone()])]), Value::Bool(true));

        let scope = Weak::new();
        let mut owned = false;
        let Action::Reply(el1) = reg.execute_with_shape(
            owner, &scope, "ets", "lookup_element",
            &mut [Value::U64(set_id), Value::U64(1), Value::U64(1)],
            &mut owned, Some(&opt_term_res),
        ).unwrap() else { panic!("expected reply") };
        assert_eq!(el1, Value::Some(Box::new(str_term)));
        let Action::Reply(el2) = reg.execute_with_shape(
            owner, &scope, "ets", "lookup_element",
            &mut [Value::U64(set_id), Value::U64(2), Value::U64(1)],
            &mut owned, Some(&opt_term_res),
        ).unwrap() else { panic!("expected reply") };
        assert_eq!(el2, Value::Some(Box::new(int_term)));

        // 2. Bag lookup/delete with stdlib expected shapes return Option<Term> (Term::List) and bool
        let bag_id = match exec(&reg, owner, "new_bag", vec![Value::Text("u64,u64".into()), Value::U64(0)]) {
            Value::U64(id) => id,
            other => panic!("expected u64, got {other:?}"),
        };
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(bag_id), Value::Record(vec![Value::U64(7), Value::U64(10)])]), Value::Bool(true));
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(bag_id), Value::Record(vec![Value::U64(7), Value::U64(20)])]), Value::Bool(true));

        let Action::Reply(bag_hit) = reg.execute_with_shape(
            owner, &scope, "ets", "lookup",
            &mut [Value::U64(bag_id), Value::U64(7)],
            &mut owned, Some(&opt_term_res),
        ).unwrap() else { panic!("expected reply") };
        assert!(matches!(bag_hit, Value::Some(inner) if matches!(inner.as_ref(), Value::Variant { tag: 8, .. })));

        let Action::Reply(bag_miss) = reg.execute_with_shape(
            owner, &scope, "ets", "lookup",
            &mut [Value::U64(bag_id), Value::U64(999)],
            &mut owned, Some(&opt_term_res),
        ).unwrap() else { panic!("expected reply") };
        assert_eq!(bag_miss, Value::None);

        let Action::Reply(del_ok) = reg.execute_with_shape(
            owner, &scope, "ets", "delete",
            &mut [Value::U64(bag_id), Value::U64(7)],
            &mut owned, Some(&bool_res),
        ).unwrap() else { panic!("expected reply") };
        assert_eq!(del_ok, Value::Bool(true));

        let Action::Reply(del_miss) = reg.execute_with_shape(
            owner, &scope, "ets", "delete",
            &mut [Value::U64(bag_id), Value::U64(7)],
            &mut owned, Some(&bool_res),
        ).unwrap() else { panic!("expected reply") };
        assert_eq!(del_miss, Value::Bool(false));
    }

    #[test]
    fn term_primary_key_duplicate_bag_delete_object_and_quoted_filter_ops() {
        let reg = Registry::default();
        let owner = 1u64;
        use celc_mir::sum_layout::ValueShape;
        let bool_res = ValueShape::Result(Box::new(ValueShape::Bool), Box::new(ValueShape::HeapText));
        let scope = Weak::new();
        let mut owned = false;

        // 1. Single Term primary key (term:str("abc")) insert -> member & lookup succeed
        let term_set = match exec(&reg, owner, "new_set", vec![Value::Text("Term,u64".into()), Value::U64(0)]) {
            Value::U64(id) => id,
            other => panic!("expected u64, got {other:?}"),
        };
        let key_abc = Value::Variant { tag: 6, payload: Some(Box::new(Value::Text("abc".into()))) };
        assert_eq!(
            exec(&reg, owner, "insert", vec![Value::U64(term_set), Value::Record(vec![key_abc.clone(), Value::U64(42)])]),
            Value::Bool(true)
        );
        assert_eq!(
            exec(&reg, owner, "member", vec![Value::U64(term_set), key_abc.clone()]),
            Value::Bool(true)
        );
        assert_eq!(
            exec(&reg, owner, "lookup_element", vec![Value::U64(term_set), key_abc.clone(), Value::U64(1)]),
            Value::Some(Box::new(Value::U64(42)))
        );

        // 2. Composite tuple primary key containing a Term column
        let comp_set = match exec(&reg, owner, "new_tuple_key", vec![
            Value::Text("set".into()),
            Value::Text("u64,Term,u64".into()),
            Value::Vector { capacity: 2, elements: vec![Value::U64(0), Value::U64(1)].into() },
        ]) {
            Value::U64(id) => id,
            other => panic!("expected u64, got {other:?}"),
        };
        let comp_key = Value::Record(vec![Value::U64(7), key_abc.clone()]);
        assert_eq!(
            exec(&reg, owner, "insert", vec![Value::U64(comp_set), Value::Record(vec![Value::U64(7), key_abc.clone(), Value::U64(99)])]),
            Value::Bool(true)
        );
        assert_eq!(
            exec(&reg, owner, "member", vec![Value::U64(comp_set), comp_key]),
            Value::Bool(true)
        );

        // 3. duplicate_bag delete_object returns bool when stdlib signature expects Result<bool, String>
        let dbag = match exec(&reg, owner, "new_duplicate_bag", vec![Value::Text("u64,u64".into()), Value::U64(0)]) {
            Value::U64(id) => id,
            other => panic!("expected u64, got {other:?}"),
        };
        let row = Value::Record(vec![Value::U64(1), Value::U64(10)]);
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(dbag), row.clone()]), Value::Bool(true));
        assert_eq!(exec(&reg, owner, "insert", vec![Value::U64(dbag), row.clone()]), Value::Bool(true));
        let Action::Reply(del_hit) = reg.execute_with_shape(
            owner, &scope, "ets", "delete_object",
            &mut [Value::U64(dbag), row.clone()],
            &mut owned, Some(&bool_res),
        ).unwrap() else { panic!("expected reply") };
        assert_eq!(del_hit, Value::Bool(true));
        let Action::Reply(del_miss) = reg.execute_with_shape(
            owner, &scope, "ets", "delete_object",
            &mut [Value::U64(dbag), row],
            &mut owned, Some(&bool_res),
        ).unwrap() else { panic!("expected reply") };
        assert_eq!(del_miss, Value::Bool(false));

        // 4. ETS filter comparison operators inside quotes are not split
        let schema = cel_table::ets::RowSchema::new(
            &[
                cel_table::ets::ColType::Fixed(cel_table::ets::ScalarKind::U64),
                cel_table::ets::ColType::Var(cel_table::ets::VarKind::String),
            ],
            0,
        );
        let parsed = super::parse_row_filter(&schema, r#"col1 ^= "a==""#).expect("quoted == inside ^= literal");
        assert!(matches!(
            parsed,
            cel_table::ets::RowFilter::ColBytes { col: 1, op: cel_table::ets::CmpOp::StartsWith, ref value }
                if value.as_slice() == b"a=="
        ));
    }
}
