//! Canonical, bounded, platform-independent Actor state and wire values.
//! This is a provisional schema representation; it is not the frozen ARB wire ABI.
use std::collections::BTreeMap;
pub mod async_snapshot;
pub use async_snapshot::AsyncActorSnapshotContract;
pub mod async_directory;
pub use async_directory::AsyncActorDirectory;
pub mod async_state_patch;
pub use async_state_patch::{AsyncStatePatchPlan,FieldPatch,PatchOp,PatchInput};
pub mod async_patch_directory;
pub mod bridge;
pub use async_patch_directory::AsyncStatePatchDirectory;


#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    Text(String),
    Bytes(Vec<u8>),
    Array(Vec<Value>),
    Record(BTreeMap<u32, Value>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Bool, I64, U64, Text, Bytes, Array, Record }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub id: u32,
    pub name: String,
    pub kind: Kind,
    pub default: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    /// Explicit, stable logical identity, not inferred from module symbols.
    pub type_id: u128,
    pub version: u32,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid, Truncated, Limit, DuplicateField(u32), MissingField(u32),
    WrongType(u32), WrongIdentity, Incompatible(u32), TrailingData,
}

fn write(out: &mut Vec<u8>, input: &[u8], max_total_len: usize) -> Result<(), Error> {
    if out.len().checked_add(input.len()).is_none_or(|end| end > max_total_len) {
        return Err(Error::Limit);
    }
    out.extend_from_slice(input);
    Ok(())
}
fn number(out: &mut Vec<u8>, x: u32, max_total_len: usize) -> Result<(), Error> {
    write(out, &x.to_le_bytes(), max_total_len)
}
fn checked_len(len: usize) -> Result<u32, Error> {
    u32::try_from(len).map_err(|_| Error::Limit)
}
pub const MAX_DEPTH: usize = 128;
const MAX_ARRAY_ITEMS: usize = 1_000_000;
const INITIAL_ARRAY_CAP: usize = 1024;

fn encode_into(
    v: &Value,
    out: &mut Vec<u8>,
    depth: usize,
    max_total_len: usize,
) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Limit);
    }
    match v {
        Value::Null => write(out, &[0], max_total_len),
        Value::Bool(v) => write(out, &[1, u8::from(*v)], max_total_len),
        Value::I64(v) => {
            let mut buf = [0u8; 9];
            buf[0] = 2;
            buf[1..].copy_from_slice(&v.to_le_bytes());
            write(out, &buf, max_total_len)
        }
        Value::U64(v) => {
            let mut buf = [0u8; 9];
            buf[0] = 3;
            buf[1..].copy_from_slice(&v.to_le_bytes());
            write(out, &buf, max_total_len)
        }
        Value::Text(v) => {
            let mut hdr = [0u8; 5];
            hdr[0] = 4;
            hdr[1..].copy_from_slice(&checked_len(v.len())?.to_le_bytes());
            write(out, &hdr, max_total_len)?;
            write(out, v.as_bytes(), max_total_len)
        }
        Value::Bytes(v) => {
            let mut hdr = [0u8; 5];
            hdr[0] = 5;
            hdr[1..].copy_from_slice(&checked_len(v.len())?.to_le_bytes());
            write(out, &hdr, max_total_len)?;
            write(out, v, max_total_len)
        }
        Value::Array(v) => {
            let mut hdr = [0u8; 5];
            hdr[0] = 6;
            hdr[1..].copy_from_slice(&checked_len(v.len())?.to_le_bytes());
            write(out, &hdr, max_total_len)?;
            for item in v { encode_into(item, out, depth + 1, max_total_len)?; }
            Ok(())
        }
        Value::Record(v) => {
            let mut hdr = [0u8; 5];
            hdr[0] = 7;
            hdr[1..].copy_from_slice(&checked_len(v.len())?.to_le_bytes());
            write(out, &hdr, max_total_len)?;
            for (id, item) in v {
                number(out, *id, max_total_len)?;
                encode_into(item, out, depth + 1, max_total_len)?;
            }
            Ok(())
        }
    }
}

/// Compute the exact canonical wire length without allocating a
/// serialized copy. Checks the same depth, array, field and maximum byte
/// bounds as encode(). This is suitable for Actor migration admission.
pub fn encoded_size(value:&Value)->Result<usize,Error>{
    fn add(a:usize,b:usize)->Result<usize,Error>{
        let result=a.checked_add(b).ok_or(Error::Limit)?;
        let _ = result;
        Ok(result)
    }
    fn walk(value:&Value,depth:usize)->Result<usize,Error>{
        if depth > MAX_DEPTH {
            return Err(Error::Limit);
        }
        match value {
            Value::Null=>Ok(1),
            Value::Bool(_)=>Ok(2),
            Value::I64(_)|Value::U64(_)=>Ok(9),
            Value::Text(value)=>{
                checked_len(value.len())?;
                add(5,value.len())
            }
            Value::Bytes(value)=>{
                checked_len(value.len())?;
                add(5,value.len())
            }
            Value::Array(values)=>{
                let mut size=5;
                for value in values{
                    size=add(size,walk(value,depth+1)?)?;
                }
                Ok(size)
            }
            Value::Record(values)=>{
                let mut size=5;
                for value in values.values(){
                    size=add(add(size,4)?,walk(value,depth+1)?)?;
                }
                Ok(size)
            }
        }
    }
    walk(value,0)
}

pub fn encode(v: &Value) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(encoded_size(v)?);
    encode_into(v, &mut out, 0, usize::MAX)?;
    Ok(out)
}

/// Append canonical bytes without a temporary payload allocation. The total
/// output (including its prefix) stays bounded; errors restore its old length.
pub fn append_encoded(value:&Value,out:&mut Vec<u8>)->Result<(),Error>{
    append_encoded_bounded(value,out,usize::MAX)
}

/// Append canonical bytes without a temporary payload allocation, failing fast
/// with `Error::Limit` before `out.len()` would exceed `max_total_len`.
/// On any error, `out` is truncated back to its original length.
pub fn append_encoded_bounded(
    value: &Value,
    out: &mut Vec<u8>,
    max_total_len: usize,
) -> Result<(), Error> {
    let start = out.len();
    if let Err(error) = encode_into(value, out, 0, max_total_len) {
        out.truncate(start);
        return Err(error);
    }
    Ok(())
}

struct Reader<'a> { input: &'a [u8], offset: usize, canonical: bool }
impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], Error> {
        let end = self.offset.checked_add(count).ok_or(Error::Limit)?;
        let bytes = self.input.get(self.offset..end).ok_or(Error::Truncated)?;
        self.offset = end;
        Ok(bytes)
    }
    fn u32(&mut self) -> Result<u32, Error> {
        let bytes: [u8; 4] = self.take(4)?.try_into().map_err(|_| Error::Truncated)?;
        Ok(u32::from_le_bytes(bytes))
    }
    fn value(&mut self, depth: usize) -> Result<Value, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::Limit);
        }
        let tag = self.take(1)?[0];
        match tag {
            0 => Ok(Value::Null),
            1 => match self.take(1)?[0] {
                0 => Ok(Value::Bool(false)),
                1 => Ok(Value::Bool(true)),
                _ => Err(Error::Invalid),
            },
            2 => Ok(Value::I64(i64::from_le_bytes(self.take(8)?.try_into().map_err(|_| Error::Truncated)?))),
            3 => Ok(Value::U64(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| Error::Truncated)?))),
            4 => {
                let len = self.u32()? as usize;
                let s = std::str::from_utf8(self.take(len)?).map_err(|_| Error::Invalid)?;
                Ok(Value::Text(s.to_owned()))
            }
            5 => {
                let len = self.u32()? as usize;
                Ok(Value::Bytes(self.take(len)?.to_vec()))
            }
            6 => {
                let len = self.u32()? as usize;
                if len > MAX_ARRAY_ITEMS {
                    return Err(Error::Limit);
                }
                let remaining = self.input.len().saturating_sub(self.offset);
                if len > remaining {
                    return Err(Error::Truncated);
                }
                let mut result = Vec::with_capacity(len.min(INITIAL_ARRAY_CAP));
                for _ in 0..len { result.push(self.value(depth + 1)?); }
                Ok(Value::Array(result))
            }
            7 => {
                let len = self.u32()? as usize;
                let remaining = self.input.len().saturating_sub(self.offset);
                if len.saturating_mul(5) > remaining {
                    return Err(Error::Truncated);
                }
                let mut result = BTreeMap::new();
                let mut max_seen: Option<u32> = None;
                for _ in 0..len {
                    let id = self.u32()?;
                    if let Some(prev_max) = max_seen {
                        if id <= prev_max {
                            if id == prev_max || result.contains_key(&id) {
                                return Err(Error::DuplicateField(id));
                            }
                            self.canonical = false;
                        } else {
                            max_seen = Some(id);
                        }
                    } else {
                        max_seen = Some(id);
                    }
                    result.insert(id, self.value(depth + 1)?);
                }
                Ok(Value::Record(result))
            }
            _ => Err(Error::Invalid),
        }
    }
}

pub fn decode(bytes: &[u8]) -> Result<Value, Error> {
    let mut reader = Reader { input: bytes, offset: 0, canonical: true };
    let value = reader.value(0)?;
    if reader.offset != bytes.len() { return Err(Error::TrailingData); }
    // Tags, bools, fixed-width lengths/numbers, UTF-8 and full consumption
    // were checked while reading. Strict record order is the remaining
    // canonicality condition, including records nested in arrays/records.
    if !reader.canonical { return Err(Error::Invalid); }
    Ok(value)
}

fn kind_matches(v: &Value, kind: Kind) -> bool {
    matches!((v, kind),
        (Value::Bool(_), Kind::Bool) |
        (Value::I64(_), Kind::I64) |
        (Value::U64(_), Kind::U64) |
        (Value::Text(_), Kind::Text) |
        (Value::Bytes(_), Kind::Bytes) |
        (Value::Array(_), Kind::Array) |
        (Value::Record(_), Kind::Record))
}

impl Schema {
    /// Validate the schema declaration independently from a particular
    /// state/argument value. Required (non-defaulted) fields remain legal.
    pub fn validate_definition(&self) -> Result<(), Error> {
        if self.version == 0 || self.type_id == 0 { return Err(Error::Invalid); }
        if self.fields.len() <= 16 {
            // Small message/state schemas are common. Preserve declaration
            // order and error precedence without allocating an index twice.
            for (index,field) in self.fields.iter().enumerate() {
                if field.id == 0 { return Err(Error::Invalid); }
                if self.fields[..index].iter().any(|previous|previous.id==field.id) {
                    return Err(Error::DuplicateField(field.id));
                }
                if field.default.as_ref().is_some_and(|value|!kind_matches(value,field.kind)) {
                    return Err(Error::WrongType(field.id));
                }
            }
            return Ok(());
        }
        let mut definitions = BTreeMap::new();
        for field in &self.fields {
            if field.id == 0 { return Err(Error::Invalid); }
            if definitions.insert(field.id, field).is_some() {
                return Err(Error::DuplicateField(field.id));
            }
            if let Some(default) = &field.default {
                if !kind_matches(default, field.kind) {
                    return Err(Error::WrongType(field.id));
                }
            }
        }
        Ok(())
    }
    /// Validate `value` against this schema assuming `validate_definition()`
    /// has already succeeded (e.g. for schemas stored in a validated registry).
    pub fn validate_values_unchecked_def(&self, value: &Value) -> Result<(), Error> {
        let Value::Record(record) = value else { return Err(Error::Invalid); };
        let mut matched = 0usize;
        for field in &self.fields {
            match record.get(&field.id) {
                Some(value) if kind_matches(value, field.kind) => { matched += 1; }
                Some(_) => return Err(Error::WrongType(field.id)),
                None if field.default.is_some() => {}
                None => return Err(Error::MissingField(field.id)),
            }
        }
        // Since field IDs in a validated schema are unique, `matched == record.len()`
        // proves every key in `record` matched a declared field.
        if matched < record.len() {
            if self.fields.len() <= 16 {
                for id in record.keys() {
                    if !self.fields.iter().any(|field| field.id == *id) {
                        return Err(Error::Incompatible(*id));
                    }
                }
            } else {
                let definitions: BTreeMap<u32, ()> =
                    self.fields.iter().map(|field| (field.id, ())).collect();
                for id in record.keys() {
                    if !definitions.contains_key(id) {
                        return Err(Error::Incompatible(*id));
                    }
                }
            }
        }
        Ok(())
    }
    pub fn validate(&self, value: &Value) -> Result<(), Error> {
        self.validate_definition()?;
        self.validate_values_unchecked_def(value)
    }

    /// Convert any valid record into the complete canonical in-memory
    /// representation, filling all omitted defaulted fields. Host state
    /// must be stored in this materialized form; guests may not interpret
    /// absent defaulted fields as uninitialized memory or invalid state.
    pub fn materialize(&self, input: &Value) -> Result<Value, Error> {
        self.validate(input)?;
        let Value::Record(record) = input else { return Err(Error::Invalid); };
        let mut completed = record.clone();
        for field in &self.fields {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                completed.entry(field.id)
            {
                let Some(default) = &field.default else {
                    return Err(Error::MissingField(field.id));
                };
                entry.insert(default.clone());
            }
        }
        let output = Value::Record(completed);
        // validate(input) checked every definition, provided field, unknown
        // ID and default kind. Only missing, validated defaults were inserted.
        Ok(output)
    }

    /// Materialize a caller-owned record without cloning its existing fields.
    /// Definitions and all provided values are checked before inserting defaults.
    pub fn materialize_owned(&self, input: Value) -> Result<Value, Error> {
        self.validate(&input)?;
        let Value::Record(mut record) = input else { return Err(Error::Invalid); };
        for field in &self.fields {
            if let std::collections::btree_map::Entry::Vacant(entry) = record.entry(field.id) {
                let Some(default) = &field.default else { return Err(Error::MissingField(field.id)); };
                entry.insert(default.clone());
            }
        }
        Ok(Value::Record(record))
    }

    /// Strict, explicit field-number-preserving translation. Removed fields are
    /// rejected rather than silently dropping live state.
    pub fn adapt(&self, target: &Schema, source: &Value) -> Result<Value, Error> {
        if self.type_id != target.type_id { return Err(Error::WrongIdentity); }
        if target.version < self.version { return Err(Error::Incompatible(0)); }
        self.validate(source)?;
        let Value::Record(old) = source else { return Err(Error::Invalid); };
        // Validate once, then build a log-time target field index.
        // Repeated .iter().find() for every state field was quadratic.
        target.validate_definition()?;
        let mut next = BTreeMap::new();
        if target.fields.len() <= 16 {
            for (id, value) in old {
                let field = target.fields.iter().find(|f| f.id == *id)
                    .ok_or(Error::Incompatible(*id))?;
                if !kind_matches(value, field.kind) { return Err(Error::Incompatible(*id)); }
                next.insert(*id, value.clone());
            }
        } else {
            let target_fields: BTreeMap<u32, &Field> =
                target.fields.iter().map(|field| (field.id, field)).collect();
            for (id, value) in old {
                let field = target_fields.get(id).ok_or(Error::Incompatible(*id))?;
                if !kind_matches(value, field.kind) { return Err(Error::Incompatible(*id)); }
                next.insert(*id, value.clone());
            }
        }
        for field in &target.fields {
            if let std::collections::btree_map::Entry::Vacant(entry) = next.entry(field.id) {
                entry.insert(field.default.clone().ok_or(Error::MissingField(field.id))?);
            }
        }
        // `target.validate_definition()` verified unique non-zero IDs and default kinds;
        // every migrated value came from either a kind-checked `old` field present in `target`
        // or a validated `target` default, so `next` is guaranteed valid for `target`.
        Ok(Value::Record(next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn small_and_large_mutable_schemas_keep_defaults_and_error_precedence(){
        for count in [1u32,16,17,48] {
            let fields=(1..=count).rev().map(|id|Field{id,name:format!("f{id}"),kind:Kind::U64,default:Some(Value::U64(u64::from(id)))}).collect();
            let mut schema=Schema{type_id:1,version:1,fields};
            let input=Value::Record(BTreeMap::new());let output=schema.materialize(&input).unwrap();schema.validate(&output).unwrap();
            let Value::Record(values)=output else{panic!("record")};assert_eq!(values.len(),count as usize);
            for id in 1..=count{assert_eq!(values.get(&id),Some(&Value::U64(u64::from(id))));}
            assert_eq!(schema.validate(&Value::Record(BTreeMap::from([(count+1,Value::U64(0))]))),Err(Error::Incompatible(count+1)));
            schema.fields[0].default=None;
            assert_eq!(schema.materialize(&input),Err(Error::MissingField(count)));
            schema.fields[0].default=Some(Value::Bool(false));
            assert_eq!(schema.materialize(&input),Err(Error::WrongType(count)));
            schema.fields[0].default=Some(Value::U64(0));let duplicate=schema.fields[0].clone();schema.fields.push(duplicate);
            assert_eq!(schema.validate(&input),Err(Error::DuplicateField(count)));
        }
    }
    #[test]
    fn append_encoding_matches_payload_and_rolls_back_partial_failure(){
        let value=Value::Record(BTreeMap::from([(1,Value::Array(vec![Value::U64(u64::MAX),Value::Text("中\0文".into())]))]));
        let mut out=vec![99,42];append_encoded(&value,&mut out).unwrap();
        assert_eq!(&out[..2],&[99,42]);assert_eq!(&out[2..],encode(&value).unwrap());
        let mut deep=Value::Null;
        for _ in 0..64{deep=Value::Array(vec![deep]);}
        append_encoded(&deep,&mut out).unwrap();
    }

    #[test]
    fn append_encoded_bounded_fails_fast_and_truncates_cleanly() {
        let payload = Value::Record(BTreeMap::from([
            (1, Value::Text("hello".into())),
            (2, Value::Bytes(vec![7u8; 64])),
        ]));
        let exact = encoded_size(&payload).unwrap();
        let mut out = vec![0xAA, 0xBB];
        let start = out.len();
        assert_eq!(
            append_encoded_bounded(&payload, &mut out, start + exact - 1),
            Err(Error::Limit)
        );
        assert_eq!(out, vec![0xAA, 0xBB], "buffer must not retain partial bytes on Limit");
        append_encoded_bounded(&payload, &mut out, start + exact).unwrap();
        assert_eq!(out.len(), 2 + exact);
        assert_eq!(decode(&out[2..]).unwrap(), payload);
    }
    #[test]
    fn canonical_reader_rejects_nested_order_duplicates_and_bad_scalar_bytes(){
        let unsorted=[7,2,0,0,0,2,0,0,0,0,1,0,0,0,0];
        for prefix in [vec![],vec![6,1,0,0,0],vec![7,1,0,0,0,0,0,0,0]] {
            let mut data=prefix;data.extend_from_slice(&unsorted);
            assert_eq!(decode(&data),Err(Error::Invalid));
        }
        let duplicate=[7,2,0,0,0,1,0,0,0,0,1,0,0,0,0];
        assert_eq!(decode(&duplicate),Err(Error::DuplicateField(1)));
        assert_eq!(decode(&[1,2]),Err(Error::Invalid));
        assert_eq!(decode(&[4,1,0,0,0,255]),Err(Error::Invalid));
        assert_eq!(decode(&[0,0]),Err(Error::TrailingData));
        let values=Value::Array(vec![Value::I64(i64::MIN),Value::U64(u64::MAX),Value::Bool(false),Value::Text("中\0文".into()),Value::Bytes(vec![0,255]),Value::Record(BTreeMap::from([(0,Value::Null),(u32::MAX,Value::Bool(true))]))]);
        let bytes=encode(&values).unwrap();assert_eq!(decode(&bytes).unwrap(),values);
    }
    #[test]
    fn encoded_size_matches_actual_wire_bytes_without_serializing(){
        let cases=[
            Value::Null, Value::Bool(true), Value::I64(-42), Value::U64(123),
            Value::Text("中文".into()), Value::Bytes(vec![0,1,255]),
            Value::Array(vec![Value::Null,Value::Bool(false)]),
            Value::Record(BTreeMap::from([
                (2,Value::Array(vec![Value::I64(5)])),
                (8,Value::Text("hello".into()))
            ])),
        ];
        for value in &cases {
            assert_eq!(encoded_size(value).unwrap(),encode(value).unwrap().len());
        }
        let large=Value::Bytes(vec![0;17*1024*1024]);
        assert_eq!(encoded_size(&large).unwrap(),encode(&large).unwrap().len());
    }
    #[test]
    fn encoded_size_supports_deep_nesting_and_many_fields(){
        let mut value=Value::Null;
        for _ in 0..64 {value=Value::Array(vec![value]);}
        assert_eq!(encoded_size(&value).unwrap(),encode(&value).unwrap().len());
        let many=Value::Array(vec![Value::Null;5000]);
        assert_eq!(encoded_size(&many).unwrap(),encode(&many).unwrap().len());
    }
    #[test]
    fn canonical_round_trip() {
        let value = Value::Record(BTreeMap::from([
            (2, Value::Text("你好".into())), (9, Value::Array(vec![Value::I64(-7)]))
        ]));
        assert_eq!(decode(&encode(&value).unwrap()).unwrap(), value);
    }
    #[test]
    fn duplicate_and_unsorted_rejected() {
        let unsorted = [7, 2, 0, 0, 0, 2, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        assert_eq!(decode(&unsorted), Err(Error::Invalid));
    }
    #[test]
    fn materializes_optional_fields_into_canonical_state() {
        let schema = Schema { type_id: 7, version: 1, fields: vec![
            Field { id: 1, name: "gold".into(), kind: Kind::I64, default: None },
            Field { id: 2, name: "energy".into(), kind: Kind::U64,
                default: Some(Value::U64(100)) },
        ] };
        let input = Value::Record(BTreeMap::from([(1, Value::I64(5))]));
        assert_eq!(schema.materialize(&input).unwrap(),
            Value::Record(BTreeMap::from([
                (1,Value::I64(5)), (2,Value::U64(100))
            ])));
    }
    #[test]
    fn owned_materialization_retains_buffers_and_matches_borrowed_validation() {
        let schema = Schema { type_id: 7, version: 1, fields: vec![
            Field { id: 1, name: "payload".into(), kind: Kind::Bytes, default: None },
            Field { id: 2, name: "count".into(), kind: Kind::U64, default: Some(Value::U64(9)) },
        ] };
        let bytes = vec![0xa5; 4096]; let allocation = bytes.as_ptr();
        let input = Value::Record(BTreeMap::from([(1, Value::Bytes(bytes))]));
        let expected = schema.materialize(&input).unwrap();
        let result = schema.materialize_owned(input).unwrap(); assert_eq!(result, expected);
        let Value::Record(record) = result else { panic!("record") };
        let Value::Bytes(bytes) = &record[&1] else { panic!("bytes") }; assert_eq!(bytes.as_ptr(), allocation);
        for invalid in [Value::Null, Value::Record(BTreeMap::new()),
            Value::Record(BTreeMap::from([(1, Value::U64(1))])),
            Value::Record(BTreeMap::from([(1, Value::Bytes(vec![])), (99, Value::Bool(true))]))] {
            assert_eq!(schema.materialize_owned(invalid.clone()), schema.materialize(&invalid));
        }
        let bad_default = Schema { fields: vec![Field { id: 1, name: "bad".into(), kind: Kind::U64, default: Some(Value::Bool(true)) }], ..schema };
        assert!(bad_default.materialize_owned(Value::Record(BTreeMap::new())).is_err());
    }
    #[test]
    fn additive_defaults_without_loss() {
        let v1 = Schema { type_id: 7, version: 1, fields: vec![
            Field { id: 1, name: "gold".into(), kind: Kind::I64, default: None },
        ]};
        let v2 = Schema { type_id: 7, version: 2, fields: vec![
            v1.fields[0].clone(),
            Field { id: 2, name: "energy".into(), kind: Kind::U64, default: Some(Value::U64(100)) },
        ]};
        let old = Value::Record(BTreeMap::from([(1, Value::I64(22))]));
        let new = v1.adapt(&v2, &old).unwrap();
        assert_eq!(new, Value::Record(BTreeMap::from([(1, Value::I64(22)), (2, Value::U64(100))])));
        assert!(v2.adapt(&v1, &new).is_err());
    }
    #[test]
    fn non_adjacent_duplicate_and_unsorted_after_dip() {
        // Record with fields [5, 2, 5] -> DuplicateField(5) even though 5 > 2
        let dup_after_dip = [
            7, 3, 0, 0, 0,
            5, 0, 0, 0, 0,
            2, 0, 0, 0, 0,
            5, 0, 0, 0, 0,
        ];
        assert_eq!(decode(&dup_after_dip), Err(Error::DuplicateField(5)));
        // Record with fields [5, 2, 6] -> Invalid (non-canonical), not DuplicateField
        let unsorted_then_rising = [
            7, 3, 0, 0, 0,
            5, 0, 0, 0, 0,
            2, 0, 0, 0, 0,
            6, 0, 0, 0, 0,
        ];
        assert_eq!(decode(&unsorted_then_rising), Err(Error::Invalid));
    }
    #[test]
    fn adapt_large_and_small_schemas_match_validation() {
        for count in [4u32, 20] {
            let v1_fields: Vec<Field> = (1..=count)
                .map(|id| Field { id, name: format!("f{id}"), kind: Kind::U64, default: Some(Value::U64(id as u64)) })
                .collect();
            let mut v2_fields = v1_fields.clone();
            v2_fields.push(Field { id: count + 1, name: "extra".into(), kind: Kind::Bool, default: Some(Value::Bool(true)) });
            let v1 = Schema { type_id: 99, version: 1, fields: v1_fields };
            let v2 = Schema { type_id: 99, version: 2, fields: v2_fields };
            let src = Value::Record(BTreeMap::from([(1, Value::U64(777))]));
            let adapted = v1.adapt(&v2, &src).unwrap();
            v2.validate(&adapted).unwrap();
            let Value::Record(rec) = adapted else { panic!("record") };
            assert_eq!(rec.len(), (count + 1) as usize);
            assert_eq!(rec.get(&1), Some(&Value::U64(777)));
            assert_eq!(rec.get(&(count + 1)), Some(&Value::Bool(true)));
        }
    }

    #[test]
    fn decode_rejects_unbounded_array_prealloc_and_deep_recursion() {
        // 5-byte payload claiming 0xFFFF_FFFF array elements must not OOM.
        let oom_array = [6u8, 0xFF, 0xFF, 0xFF, 0xFF];
        assert_eq!(decode(&oom_array), Err(Error::Limit));
        // Truncated array length within MAX_ARRAY_ITEMS but larger than input.
        let trunc_array = [6u8, 0x10, 0x00, 0x00, 0x00];
        assert_eq!(decode(&trunc_array), Err(Error::Truncated));
        // Truncated record count claiming more entries than remaining bytes.
        let trunc_rec = [7u8, 0x10, 0x00, 0x00, 0x00];
        assert_eq!(decode(&trunc_rec), Err(Error::Truncated));
        // Deeply nested value exceeding MAX_DEPTH must fail cleanly in encode/encoded_size/decode.
        let mut deep = Value::Null;
        for _ in 0..=(MAX_DEPTH + 2) {
            deep = Value::Array(vec![deep]);
        }
        assert_eq!(encoded_size(&deep), Err(Error::Limit));
        assert_eq!(encode(&deep), Err(Error::Limit));
        let mut wire = Vec::new();
        for _ in 0..=(MAX_DEPTH + 2) {
            wire.extend_from_slice(&[6, 1, 0, 0, 0]);
        }
        wire.push(0);
        assert_eq!(decode(&wire), Err(Error::Limit));
    }
}
