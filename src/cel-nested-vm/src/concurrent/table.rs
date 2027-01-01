use super::reclaim::ManagedTable;
use cel_table::bag::BagTable;
use cel_table::cache::CacheTable;
use cel_table::zset::ZSetTable;
use cel_table::ordered_set::OrderedSetTable;
use cel_table::snapshots::{Condition, Error, Row, SnapshotTable};
use cel_table::SmallBytes;
use celc_mir::sum_layout::{ValueShape, FloatValue, SharedBytes, Value};

pub(super) fn is_write_op(module: &str, op: &str) -> bool {
    match module {
        "table" => matches!(
            op,
            "put"
                | "put_if_absent"
                | "compare_exchange"
                | "remove"
                | "remove_if_version"
                | "init_counter"
                | "update_counter"
                | "put_many"
                | "clear"
        ),
        "ordered_set_table" => matches!(
            op,
            "put"
                | "put_if_absent"
                | "compare_exchange"
                | "remove"
                | "remove_if_version"
                | "init_counter"
                | "update_counter"
                | "remove_range"
                | "clear"
        ),
        "bag_table" | "duplicate_bag_table" => {
            matches!(op, "insert" | "delete_key" | "delete_object" | "clear")
        }
        "zset_table" => matches!(op, "zadd" | "zincrby" | "zrem" | "clear"),
        "cache_table" => matches!(
            op,
            "put" | "put_ex" | "persist" | "remove" | "evict_expired" | "clear"
        ),
        "ets" => super::ets_bridge::is_write_op(op),
        _ => true,
    }
}

pub(super) fn create(module: &str, op: &str, args: &[Value]) -> Result<ManagedTable, String> {
    if module == "ets" {
        return super::ets_bridge::create(op, args);
    }
    let (rows, bytes) = match (op, args) {
        ("new_unbounded", []) if matches!(module, "table" | "ordered_set_table" | "bag_table" | "duplicate_bag_table") =>
            (usize::MAX, usize::MAX),
        ("new", [Value::U64(rows @ 1..), Value::U64(bytes @ 1..)]) => (
            usize::try_from(*rows).map_err(|_| "row capacity exceeds native address space")?,
            usize::try_from(*bytes).map_err(|_| "byte capacity exceeds native address space")?,
        ),
        _ => return Err("invalid table constructor or non-positive capacity".into()),
    };
    let max_shards = cel_memory::topology::scheduler_count()
        .saturating_mul(4)
        .clamp(16, 256)
        .next_power_of_two();
    let shards = cel_memory::topology::prev_or_eq_power_of_two((rows / 256).clamp(1, max_shards));
    Ok(match module {
        "table" => ManagedTable::Set(SnapshotTable::new(shards, rows, bytes)),
        "ordered_set_table" => ManagedTable::OrderedSet(OrderedSetTable::new(rows, bytes)),
        "bag_table" => ManagedTable::Bag(BagTable::new_bag(shards, rows, bytes)),
        "duplicate_bag_table" => {
            ManagedTable::DuplicateBag(BagTable::new_duplicate_bag(shards, rows, bytes))
        }
        "zset_table" => ManagedTable::ZSet(ZSetTable::new(rows, bytes)),
        "cache_table" => ManagedTable::Cache(CacheTable::new(shards, rows, bytes)),
        _ => return Err("unknown table module".into()),
    })
}

fn bytes(v: &Value) -> Result<&[u8], String> {
    match v {
        Value::Bytes(b) => Ok(b),
        _ => Err("expected Binary".into()),
    }
}

// Shared keys can be compared in place. Move a unique allocation so insertion
// can adopt it without copying even when the key was constructed for this call.
fn set_key(v: &mut Value) -> Result<std::borrow::Cow<'_, [u8]>, String> {
    if matches!(v, Value::Bytes(b) if b.is_unique_vec()) {
        let Value::Bytes(b) = std::mem::replace(v, Value::None) else {
            unreachable!()
        };
        return Ok(std::borrow::Cow::Owned(b.into_vec()));
    }
    Ok(std::borrow::Cow::Borrowed(bytes(v)?))
}

pub(super) fn message(e: Error) -> String {
    match e {
        Error::Full => "table entry limit reached",
        Error::ByteLimit => "table byte limit reached",
        Error::VersionExhausted => "table revisions exhausted",
        Error::Overflow => "table counter overflow",
        Error::InvalidCounter => "expected an existing eight-byte big-endian i64 counter",
    }
    .into()
}

fn shared_bytes(bytes: &SmallBytes) -> SharedBytes {
    if let Some(arc) = bytes.as_heap_arc() {
        SharedBytes::from(std::sync::Arc::clone(arc))
    } else if let Ok(word) = <[u8; 8]>::try_from(bytes.as_slice()) {
        SharedBytes::from(word)
    } else {
        SharedBytes::from(bytes.as_slice())
    }
}

fn snapshot(row: Option<Row>, versioned: bool) -> Value {
    row.map_or(Value::None, |r| {
        let value = Value::Bytes(shared_bytes(&r.bytes));
        Value::Some(Box::new(if versioned {
            Value::Record(vec![Value::U64(r.version), value])
        } else {
            value
        }))
    })
}

fn pair_option(entry: Option<(Box<[u8]>, Row)>) -> Value {
    entry.map_or(Value::None, |(k, r)| {
        Value::Some(Box::new(Value::Record(vec![
            Value::Bytes(k.into_vec().into()),
            Value::Bytes(shared_bytes(&r.bytes)),
        ])))
    })
}

fn pair_vec(entries: Vec<(Box<[u8]>, Row)>) -> Value {
    let elements: Vec<Value> = entries
        .into_iter()
        .map(|(k, r)| {
            Value::Record(vec![
                Value::Bytes(k.into_vec().into()),
                Value::Bytes(shared_bytes(&r.bytes)),
            ])
        })
        .collect();
    Value::Vector {
        capacity: elements.len(),
        elements: elements.into(),
    }
}

pub(super) type DetachedClear = (usize, Vec<Box<dyn std::any::Any + Send>>);

pub(super) fn execute(
    table: &ManagedTable,
    op: &str,
    args: &mut [Value],
    expected: Option<&ValueShape>,
) -> Result<(Value, Option<DetachedClear>), String> {
    if op == "clear" && args.is_empty() {
        let (count, detached) = match table {
            ManagedTable::Set(t) => t.clear_detached(),
            ManagedTable::Bag(t) | ManagedTable::DuplicateBag(t) => t.clear_detached(),
            ManagedTable::Cache(t) => t.clear_detached(),
            ManagedTable::OrderedSet(t) => t.clear_detached(),
            ManagedTable::ZSet(t) => t.clear_detached(),
            ManagedTable::EtsSet(t) => (t.delete_all_objects(), Vec::new()),
            ManagedTable::EtsOrderedSet(t) => (t.delete_all_objects(), Vec::new()),
            ManagedTable::EtsBag(t) => (t.delete_all_objects(), Vec::new()),
            ManagedTable::EtsDuplicateBag(t) => (t.delete_all_objects(), Vec::new()),
        };
        let pending = if detached.is_empty() {
            None
        } else {
            Some((count, detached))
        };
        return Ok((Value::U64(count as u64), pending));
    }
    let val = match table {
        ManagedTable::Set(set) => execute_set(set, op, args)?,
        ManagedTable::OrderedSet(ord) => execute_ordered_set(ord, op, args)?,
        ManagedTable::Bag(bag) | ManagedTable::DuplicateBag(bag) => execute_bag(bag, op, args)?,
        ManagedTable::ZSet(zset) => execute_zset(zset, op, args)?,
        ManagedTable::Cache(cache) => execute_cache(cache, op, args)?,
        ManagedTable::EtsSet(set) => super::ets_bridge::execute_set(set, op, args, expected)?,
        ManagedTable::EtsOrderedSet(ord) => super::ets_bridge::execute_ordered_set(ord, op, args, expected)?,
        ManagedTable::EtsBag(bag) => super::ets_bridge::execute_bag(bag, op, args, expected)?,
        ManagedTable::EtsDuplicateBag(dbag) => super::ets_bridge::execute_duplicate_bag(dbag, op, args, expected)?,
    };
    Ok((val, None))
}

pub(super) fn execute_set(table: &SnapshotTable, op: &str, args: &mut [Value]) -> Result<Value, String> {
    use Value::{Bool, Vector, I64, U64};
    Ok(match (op, args) {
        ("len", []) => U64(table.len() as u64),
        ("used_bytes", []) => U64(table.used_bytes() as u64),
        ("clear", []) => U64(table.clear() as u64),
        ("scan", [U64(cursor), U64(limit)]) => {
            let (next, entries) = table
                .scan(*cursor, usize::try_from(*limit).unwrap_or(usize::MAX), usize::MAX)
                .map_err(message)?;
            Value::Record(vec![U64(next), pair_vec(entries)])
        }
        ("get" | "get_versioned", [key]) => {
            snapshot(table.get(bytes(key)?), op == "get_versioned")
        }
        ("put" | "put_if_absent", [key, value]) => {
            let key = set_key(key)?;
            let value = bytes(value)?;
            let condition = if op == "put" {
                Condition::Any
            } else {
                Condition::Absent
            };
            Bool(table.put_bytes(key, value, condition).map_err(message)?)
        }
        ("compare_exchange", [key, U64(version), value]) => {
            let key = set_key(key)?;
            let value = bytes(value)?;
            Bool(
                table
                    .put_bytes(key, value, Condition::Version(*version))
                    .map_err(message)?,
            )
        }
        ("remove", [key]) => Bool(table.remove(bytes(key)?, None)),
        ("init_counter", [key, I64(initial)]) => {
            let key = set_key(key)?;
            Bool(
                table
                    .put_bytes(key, &initial.to_be_bytes(), Condition::Absent)
                    .map_err(message)?,
            )
        }
        ("get_counter", [key]) => match table.get(bytes(key)?) {
            Some(r) => Value::Some(Box::new(I64(r.counter().map_err(message)?))),
            None => Value::None,
        },
        ("remove_if_version", [key, U64(version)]) => {
            Bool(table.remove(bytes(key)?, Some(*version)))
        }
        ("update_counter", [key, I64(delta)]) => I64(table
            .update_counter(bytes(key)?, *delta)
            .map_err(message)?),
        ("get_many", [Vector { elements: keys, .. }]) => {
            let mut elements = Vec::with_capacity(keys.len());
            for key in keys.iter() {
                let row = table.get(bytes(key)?);
                elements.push(snapshot(row, false));
            }
            Vector {
                capacity: elements.len(),
                elements: elements.into(),
            }
        }
        (
            "put_many",
            [Vector { elements: keys, .. }, Vector {
                elements: values, ..
            }],
        ) if keys.len() == values.len() => {
            for (k, v) in keys.iter().zip(values.iter()) {
                let _ = bytes(k)?;
                let _ = bytes(v)?;
            }
            let mut count = 0;
            for (k, v) in keys.iter_mut().zip(values.iter()) {
                match table.put_bytes(set_key(k)?, bytes(v)?, Condition::Any) {
                    Ok(_) => count += 1,
                    Err(Error::Full | Error::ByteLimit) => break,
                    Err(e) => return Err(message(e)),
                }
            }
            U64(count)
        }
        _ => return Err("invalid shared table arguments or batch size".into()),
    })
}

fn execute_ordered_set(
    table: &OrderedSetTable,
    op: &str,
    args: &mut [Value],
) -> Result<Value, String> {
    use Value::{Bool, I64, U64};
    Ok(match (op, args) {
        ("len", []) => U64(table.len() as u64),
        ("used_bytes", []) => U64(table.used_bytes() as u64),
        ("clear", []) => U64(table.clear() as u64),
        ("get" | "get_versioned", [key]) => {
            snapshot(table.get(bytes(key)?), op == "get_versioned")
        }
        ("put" | "put_if_absent", [key, value]) => {
            let key = set_key(key)?;
            let value = bytes(value)?;
            let condition = if op == "put" {
                Condition::Any
            } else {
                Condition::Absent
            };
            Bool(table.put_bytes(key, value, condition).map_err(message)?)
        }
        ("compare_exchange", [key, U64(version), value]) => {
            let key = set_key(key)?;
            let value = bytes(value)?;
            Bool(
                table
                    .put_bytes(key, value, Condition::Version(*version))
                    .map_err(message)?,
            )
        }
        ("remove", [key]) => Bool(table.remove(bytes(key)?, None)),
        ("remove_if_version", [key, U64(version)]) => {
            Bool(table.remove(bytes(key)?, Some(*version)))
        }
        ("init_counter", [key, I64(initial)]) => {
            let key = set_key(key)?;
            Bool(
                table
                    .put_bytes(key, &initial.to_be_bytes(), Condition::Absent)
                    .map_err(message)?,
            )
        }
        ("get_counter", [key]) => match table.get(bytes(key)?) {
            Some(r) => Value::Some(Box::new(I64(r.counter().map_err(message)?))),
            None => Value::None,
        },
        ("update_counter", [key, I64(delta)]) => I64(table
            .update_counter(bytes(key)?, *delta)
            .map_err(message)?),
        ("first", []) => pair_option(table.first()),
        ("last", []) => pair_option(table.last()),
        ("next", [key]) => pair_option(table.next(bytes(key)?)),
        ("prev", [key]) => pair_option(table.prev(bytes(key)?)),
        ("range", [start, end, U64(limit)]) => {
            let entries = table
                .range(
                    bytes(start)?,
                    bytes(end)?,
                    usize::try_from(*limit).unwrap_or(usize::MAX),
                    usize::MAX,
                )
                .map_err(message)?;
            pair_vec(entries)
        }
        ("prefix", [prefix, U64(limit)]) => {
            let entries = table
                .prefix(bytes(prefix)?, usize::try_from(*limit).unwrap_or(usize::MAX), usize::MAX)
                .map_err(message)?;
            pair_vec(entries)
        }
        ("remove_range", [start, end]) => {
            U64(table.remove_range(bytes(start)?, bytes(end)?) as u64)
        }
        _ => {
            return Err(
                "invalid ordered_set_table arguments or batch size".into(),
            )
        }
    })
}

fn execute_bag(table: &BagTable, op: &str, args: &mut [Value]) -> Result<Value, String> {
    use Value::{Bool, Vector, U64};
    Ok(match (op, args) {
        ("len", []) => U64(table.len() as u64),
        ("used_bytes", []) => U64(table.used_bytes() as u64),
        ("clear", []) => U64(table.clear() as u64),
        ("insert", [key, value]) => {
            let k = set_key(key)?;
            let v = bytes(value)?;
            Bool(table.insert_bytes(k, v).map_err(message)?)
        }
        ("lookup", [key]) => {
            let values = table
                .lookup(bytes(key)?, usize::MAX)
                .map_err(message)?;
            let elements: Vec<Value> = values
                .into_iter()
                .map(|v| Value::Bytes(v.to_vec().into()))
                .collect();
            Vector {
                capacity: elements.len(),
                elements: elements.into(),
            }
        }
        ("contains", [key, value]) => Bool(table.contains(
            bytes(key)?,
            bytes(value)?,
        )),
        ("count", [key]) => U64(table.count(bytes(key)?) as u64),
        ("delete_key", [key]) => U64(table.delete_key(bytes(key)?) as u64),
        ("delete_object", [key, value]) => U64(table.delete_object(
            bytes(key)?,
            bytes(value)?,
        ) as u64),
        _ => return Err("invalid bag table arguments".into()),
    })
}

fn zset_pair_vec(entries: Vec<(std::sync::Arc<[u8]>, f64)>) -> Value {
    let elements: Vec<Value> = entries
        .into_iter()
        .map(|(k, score)| {
            Value::Record(vec![
                Value::Bytes(k.to_vec().into()),
                Value::Float(FloatValue::F64(score.to_bits())),
            ])
        })
        .collect();
    Value::Vector {
        capacity: elements.len(),
        elements: elements.into(),
    }
}

fn execute_zset(table: &ZSetTable, op: &str, args: &mut [Value]) -> Result<Value, String> {
    use Value::{Bool, Float, U64};
    Ok(match (op, args) {
        ("len", []) => U64(table.len() as u64),
        ("used_bytes", []) => U64(table.used_bytes() as u64),
        ("clear", []) => U64(table.clear() as u64),
        ("zadd", [member, Float(FloatValue::F64(score))]) => Bool(table.zadd(bytes(member)?, f64::from_bits(*score))?),
        ("zincrby", [member, Float(FloatValue::F64(delta))]) => Float(FloatValue::F64(table.zincrby(bytes(member)?, f64::from_bits(*delta))?.to_bits())),
        ("zscore", [member]) => table
            .zscore(bytes(member)?)
            .map_or(Value::None, |s| Value::Some(Box::new(Float(FloatValue::F64(s.to_bits()))))),
        ("zrem", [member]) => Bool(table.zrem(bytes(member)?)),
        ("zrank", [member]) => table
            .zrank(bytes(member)?)
            .map_or(Value::None, |r| Value::Some(Box::new(U64(r as u64)))),
        ("zrevrank", [member]) => table
            .zrevrank(bytes(member)?)
            .map_or(Value::None, |r| Value::Some(Box::new(U64(r as u64)))),
        ("zrange", [U64(start), U64(stop)]) => {
            zset_pair_vec(table.zrange(*start as usize, *stop as usize, usize::MAX))
        }
        ("zrevrange", [U64(start), U64(stop)]) => {
            zset_pair_vec(table.zrevrange(*start as usize, *stop as usize, usize::MAX))
        }
        ("zrange_by_score", [Float(FloatValue::F64(min_s)), Float(FloatValue::F64(max_s)), U64(limit)]) => {
            let cap = usize::try_from(*limit).unwrap_or(usize::MAX);
            zset_pair_vec(table.zrange_by_score(f64::from_bits(*min_s), f64::from_bits(*max_s), cap)?)
        }
        _ => return Err("invalid zset_table arguments".into()),
    })
}

fn execute_cache(table: &CacheTable, op: &str, args: &mut [Value]) -> Result<Value, String> {
    use Value::{Bool, U64};
    Ok(match (op, args) {
        ("len", []) => U64(table.len() as u64),
        ("used_bytes", []) => U64(table.used_bytes() as u64),
        ("clear", []) => U64(table.clear() as u64),
        ("put", [key, value]) => Bool(
            table
                .put(bytes(key)?, bytes(value)?)
                .map_err(message)?,
        ),
        ("put_ex", [key, value, U64(ttl_ms)]) => Bool(
            table
                .put_ex(bytes(key)?, bytes(value)?, *ttl_ms)
                .map_err(message)?,
        ),
        ("get", [key]) => table
            .get(bytes(key)?)
            .map_or(Value::None, |v| Value::Some(Box::new(Value::Bytes(v.to_vec().into())))),
        ("ttl", [key]) => table
            .ttl(bytes(key)?)
            .map_or(Value::None, |ms| Value::Some(Box::new(U64(ms)))),
        ("persist", [key]) => Bool(table.persist(bytes(key)?)),
        ("touch", [key]) => Bool(table.touch(bytes(key)?)),
        ("remove", [key]) => Bool(table.remove(bytes(key)?)),
        ("evict_expired", [U64(budget)]) => {
            U64(table.evict_expired(usize::try_from(*budget).unwrap_or(usize::MAX)) as u64)
        }
        ("stats", []) => {
            let s = table.stats();
            Value::Record(vec![
                U64(s.hits),
                U64(s.misses),
                U64(s.evictions),
                U64(s.expirations),
            ])
        }
        _ => return Err("invalid cache_table arguments".into()),
    })
}
