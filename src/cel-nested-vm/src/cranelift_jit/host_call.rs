//! Typed calls from machine code to registered NIFs and structural pattern matching.
use super::{codecs, decode_entry_value, encode_entry_value, JitContext, ShapeLayout,
    ValueShape, FAULT_CODEC, FAULT_HOST_CALL, FAULT_INVALID_VALUE, FAULT_MEMORY};
use crate::{Fault, nif::{self, Argument}};
use std::collections::HashMap;
use std::{ops::Range, sync::Arc};
use celc_mir::const_table::{ConstTable, FastBuildHasher, Storage as ConstStorage};
use celc_mir::{heap_codec, nested::{Function, Reg}};

/// Pre-encoded flat word-slot table for Copy-typed constant lookup tables.
/// Eliminates per-call `Value::clone()`, validation, and `Vec` allocation.
enum FlatKeys {
    Dense { min: i64, indices: Vec<u32> },
    SparseInt(HashMap<i64, u32, FastBuildHasher>),
}

struct OpenHashScalar {
    entries: Box<[[u64; 2]]>,
    shift: u32,
    empty_key: u64,
    default_val: u64,
}

#[derive(Clone, Copy)]
pub(super) enum InlineConstTable {
    DenseScalar {
        min: i64,
        signed_key: bool,
        ptr: usize,
        len: u64,
        default_val: u64,
    },
    OpenHashScalar {
        ptr: usize,
        shift: u32,
        empty_key: u64,
        default_val: u64,
    },
}

struct FlatConstTable {
    signed_key: bool,
    width: usize,
    slots: Vec<u64>,
    keys: FlatKeys,
    default_offset: Option<u32>,
    dense_scalar: Option<Box<[u64]>>,
    open_hash: Option<OpenHashScalar>,
}

impl FlatConstTable {
    fn encode_copy_value(shape: &ValueShape, value: &super::Value, out: &mut Vec<u64>) -> Option<()> {
        match (shape, value) {
            (ValueShape::I64, super::Value::I64(n)) => out.push(*n as u64),
            (ValueShape::U64, super::Value::U64(n)) => out.push(*n),
            (ValueShape::Narrow(k), super::Value::I64(n)) if k.signed() => out.push(*n as u64),
            (ValueShape::Narrow(_), super::Value::U64(n)) => out.push(*n),
            (ValueShape::Bool, super::Value::Bool(b)) => out.push(u64::from(*b)),
            (ValueShape::Char, super::Value::Char(c)) => out.push(u64::from(*c)),
            (ValueShape::Atom, super::Value::Atom(id)) => out.push(id.raw()),
            (ValueShape::Float(super::FloatKind::F32), super::Value::Float(celc_mir::sum_layout::FloatValue::F32(bits))) => {
                out.push(u64::from(*bits));
            }
            (ValueShape::Float(super::FloatKind::F64), super::Value::Float(celc_mir::sum_layout::FloatValue::F64(bits))) => {
                out.push(*bits);
            }
            (ValueShape::Array(elem, len), super::Value::Array(values))
                if super::is_inline_array(elem, *len) && values.len() == *len =>
            {
                for v in values {
                    Self::encode_copy_value(elem, v, out)?;
                }
            }
            (ValueShape::Struct { fields, .. }, super::Value::Record(values)) if fields.len() == values.len() => {
                for ((_, fshape), fval) in fields.iter().zip(values) {
                    Self::encode_copy_value(fshape, fval, out)?;
                }
            }
            (ValueShape::Option(inner), super::Value::None) => {
                if super::has_u64_max_niche(inner) {
                    return None;
                }
                if super::is_niche_bool_option_inner(inner) {
                    out.push(2);
                } else {
                    let inner_w = ShapeLayout::of(inner)?.slots.len();
                    out.push(0);
                    out.resize(out.len() + inner_w, 0);
                }
            }
            (ValueShape::Option(inner), super::Value::Some(payload)) => {
                if super::has_u64_max_niche(inner) {
                    return None;
                }
                if super::is_niche_bool_option_inner(inner) {
                    let super::Value::Bool(b) = payload.as_ref() else { return None; };
                    out.push(u64::from(*b));
                } else {
                    out.push(1);
                    Self::encode_copy_value(inner, payload, out)?;
                }
            }
            (ValueShape::Result(ok, err), super::Value::Ok(payload)) => {
                let total = ShapeLayout::of(shape)?.slots.len();
                let start = out.len();
                out.push(0);
                Self::encode_copy_value(ok, payload, out)?;
                let _ = err;
                if out.len() < start + total {
                    out.resize(start + total, 0);
                }
            }
            (ValueShape::Result(ok, err), super::Value::Err(payload)) => {
                let total = ShapeLayout::of(shape)?.slots.len();
                let start = out.len();
                out.push(1);
                Self::encode_copy_value(err, payload, out)?;
                let _ = ok;
                if out.len() < start + total {
                    out.resize(start + total, 0);
                }
            }
            (ValueShape::Enum { variants, .. }, super::Value::Variant { tag, payload }) => {
                if super::has_indirect_enum_variant(shape) {
                    return None;
                }
                let total = ShapeLayout::of(shape)?.slots.len();
                let start = out.len();
                out.push(u64::from(*tag));
                if let Some(p) = payload {
                    let pshape = variants.get(*tag as usize)?.1.as_ref()?;
                    Self::encode_copy_value(pshape, p, out)?;
                }
                if out.len() < start + total {
                    out.resize(start + total, 0);
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn try_from(table: &ConstTable) -> Option<Self> {
        if !table.result_shape.is_copy_value() && table.result_shape!=ValueShape::Atom {
            return None;
        }
        let signed_key = match &table.key_shape {
            ValueShape::I64 => true,
            ValueShape::U64 | ValueShape::Atom => false,
            ValueShape::Narrow(k) => k.signed(),
            _ => return None,
        };
        let width = ShapeLayout::of(&table.result_shape)?.slots.len();
        let mut slots = Vec::new();
        let default_offset = match &table.default {
            Some(val) => {
                let off = u32::try_from(slots.len()).ok()?;
                Self::encode_copy_value(&table.result_shape, val, &mut slots)?;
                Some(off)
            }
            None => None,
        };
        let keys = match &table.storage {
            ConstStorage::Dense { min, entries } => {
                let min64 = i64::try_from(*min).ok()?;
                let mut indices = vec![u32::MAX; entries.len()];
                for (i, item) in entries.iter().enumerate() {
                    if let Some(val) = item {
                        let off = u32::try_from(slots.len()).ok()?;
                        Self::encode_copy_value(&table.result_shape, val, &mut slots)?;
                        indices[i] = off;
                    }
                }
                FlatKeys::Dense { min: min64, indices }
            }
            ConstStorage::SparseInt(map) => {
                let mut flat_map = HashMap::with_capacity_and_hasher(map.len(), FastBuildHasher::default());
                for (&k, val) in map {
                    let k64 = if signed_key {
                        i64::try_from(k).ok()?
                    } else {
                        u64::try_from(k).ok()? as i64
                    };
                    let off = u32::try_from(slots.len()).ok()?;
                    Self::encode_copy_value(&table.result_shape, val, &mut slots)?;
                    flat_map.insert(k64, off);
                }
                FlatKeys::SparseInt(flat_map)
            }
            ConstStorage::Atoms(map) => {
                let mut flat_map=HashMap::with_capacity_and_hasher(map.len(),FastBuildHasher::default());
                for (&id,val) in map{
                    let off=u32::try_from(slots.len()).ok()?;
                    Self::encode_copy_value(&table.result_shape,val,&mut slots)?;
                    flat_map.insert(id.raw() as i64,off);
                }
                FlatKeys::SparseInt(flat_map)
            },
        };
        let mut dense_scalar = None;
        let mut open_hash = None;
        if width == 1 {
            if let Some(def_off) = default_offset {
                let default_val = slots[def_off as usize];
                match &keys {
                    FlatKeys::Dense { indices, .. } => {
                        let mut vals = vec![default_val; indices.len()].into_boxed_slice();
                        for (i, &off) in indices.iter().enumerate() {
                            if off != u32::MAX {
                                vals[i] = slots[off as usize];
                            }
                        }
                        dense_scalar = Some(vals);
                    }
                    FlatKeys::SparseInt(map) if !map.is_empty() && map.len() <= 2_000_000 => {
                        let cap = (map.len().saturating_mul(2)).next_power_of_two().max(8);
                        let shift = 64 - cap.trailing_zeros();
                        let mask = cap - 1;
                        let mut empty_key = 0xDEAD_BEEF_CAFE_BABEu64;
                        while map.contains_key(&(empty_key as i64)) {
                            empty_key = empty_key.wrapping_add(1);
                        }
                        let mut entries = vec![[empty_key, 0u64]; cap].into_boxed_slice();
                        for (&k64, &off) in map {
                            let ku = k64 as u64;
                            let mut idx = (ku.wrapping_mul(0x517c_c1b7_2722_0a95) >> shift) as usize;
                            while entries[idx][0] != empty_key {
                                idx = (idx + 1) & mask;
                            }
                            entries[idx] = [ku, slots[off as usize]];
                        }
                        open_hash = Some(OpenHashScalar { entries, shift, empty_key, default_val });
                    }
                    _ => {}
                }
            }
        }
        Some(Self { signed_key, width, slots, keys, default_offset, dense_scalar, open_hash })
    }

    #[inline(always)]
    fn lookup(&self, raw_word: u64) -> Option<&[u64]> {
        let key = raw_word as i64;
        let off = match &self.keys {
            FlatKeys::Dense { min, indices } => {
                let idx = if self.signed_key {
                    key.checked_sub(*min)
                } else {
                    raw_word.checked_sub(*min as u64).map(|d| d as i64)
                };
                match idx {
                    Some(i) if i >= 0 => {
                        let slot = indices.get(i as usize).copied().unwrap_or(u32::MAX);
                        if slot != u32::MAX { Some(slot) } else { self.default_offset }
                    }
                    _ => self.default_offset,
                }
            }
            FlatKeys::SparseInt(map) => map.get(&key).copied().or(self.default_offset),
        }?;
        let start = off as usize;
        Some(&self.slots[start..start + self.width])
    }
}

#[derive(Clone, Copy)]
enum FastTableOp {
    MonotonicNs,
    MonotonicUs,
    MonotonicMs,
    PdictGet,
    PdictPut,
    PdictErase,
    PdictEntries,
    PdictSize,
    TableGet { ordered: bool },
    TablePut { ordered: bool, if_absent: bool },
    TableRemove { ordered: bool },
    TableLen { ordered: bool },
    TableWhereis { module: &'static str },
    TableScan,
    OrderedFirst,
    OrderedLast,
    OrderedNext,
    OrderedPrev,
    OrderedRange,
    OrderedPrefix,
    PtermGet,
    PtermPut,
    PtermErase,
    PtermEntries,
    PtermInfo,
    AtomicLoadU64,
    AtomicStoreU64,
    AtomicFetchAddU64,
    AtomicArrayLoadU64,
    AtomicArrayStoreU64,
    AtomicArrayFetchAddU64,
    AtomicArrayLen,
    EtsInsertU64_4,
    EtsLen,
    EtsLookupElementU64,
    EtsUpdateCounterU64,
    EtsUpdateElementU64,
    EtsMemberU64,
    EtsDeleteU64,
    EtsInsert { if_absent: bool },
    EtsLookup { term_shape_id: Option<u32> },
    EtsLookupElement { term_shape_id: Option<u32> },
    EtsUpdateElement,
    EtsMember,
    EtsDelete,
    EtsDeleteObject,
    EtsTab2List { term_shape_id: Option<u32> },
    EtsSelectFilterPage { term_shape_id: Option<u32> },
    CacheGet,
    CachePut,
    CacheRemove,
    CacheLen,
    CachePutEx,
    CacheTtl,
    CacheTouch,
    BagInsert { duplicate: bool },
    BagContains { duplicate: bool },
    BagCount { duplicate: bool },
    BagDeleteKey { duplicate: bool },
    BagDeleteObject { duplicate: bool },
    BagLen { duplicate: bool },
    BagLookup { duplicate: bool },
    ZSetZadd,
    ZSetZincrby,
    ZSetZscore,
    ZSetZrem,
    ZSetLen,
    ZSetZrank { reverse: bool },
    ZSetZrange { reverse: bool },
    ZSetZrangeByScore,
    MutexTryLock,
    MutexUnlock,
    Generic,
}

impl FastTableOp {
    fn classify(callee: &str) -> Self {
        match callee {
            "std::time::monotonic_ns" => Self::MonotonicNs,
            "std::time::monotonic_us" => Self::MonotonicUs,
            "std::time::monotonic_ms" => Self::MonotonicMs,
            "std::process_dict::get" => Self::PdictGet,
            "std::process_dict::put" => Self::PdictPut,
            "std::process_dict::erase" => Self::PdictErase,
            "std::process_dict::entries" => Self::PdictEntries,
            "std::process_dict::size" => Self::PdictSize,
            "std::table::get" => Self::TableGet { ordered: false },
            "std::ordered_set_table::get" => Self::TableGet { ordered: true },
            "std::table::put" => Self::TablePut { ordered: false, if_absent: false },
            "std::table::put_if_absent" => Self::TablePut { ordered: false, if_absent: true },
            "std::ordered_set_table::put" => Self::TablePut { ordered: true, if_absent: false },
            "std::ordered_set_table::put_if_absent" => Self::TablePut { ordered: true, if_absent: true },
            "std::table::remove" => Self::TableRemove { ordered: false },
            "std::ordered_set_table::remove" => Self::TableRemove { ordered: true },
            "std::table::len" => Self::TableLen { ordered: false },
            "std::ordered_set_table::len" => Self::TableLen { ordered: true },
            "std::table::whereis" => Self::TableWhereis { module: "table" },
            "std::ordered_set_table::whereis" => Self::TableWhereis { module: "ordered_set_table" },
            "std::cache_table::whereis" => Self::TableWhereis { module: "cache_table" },
            "std::bag_table::whereis" => Self::TableWhereis { module: "bag_table" },
            "std::duplicate_bag_table::whereis" => Self::TableWhereis { module: "duplicate_bag_table" },
            "std::zset_table::whereis" => Self::TableWhereis { module: "zset_table" },
            "std::ets::whereis" => Self::TableWhereis { module: "ets" },
            "std::table::scan" => Self::TableScan,
            "std::ordered_set_table::first" => Self::OrderedFirst,
            "std::ordered_set_table::last" => Self::OrderedLast,
            "std::ordered_set_table::next" => Self::OrderedNext,
            "std::ordered_set_table::prev" => Self::OrderedPrev,
            "std::ordered_set_table::range" => Self::OrderedRange,
            "std::ordered_set_table::prefix" => Self::OrderedPrefix,
            "std::persistent_term::get" => Self::PtermGet,
            "std::persistent_term::put" => Self::PtermPut,
            "std::persistent_term::erase" => Self::PtermErase,
            "std::persistent_term::entries" => Self::PtermEntries,
            "std::persistent_term::info" => Self::PtermInfo,
            "std::atomic::load_u64" => Self::AtomicLoadU64,
            "std::atomic::store_u64" => Self::AtomicStoreU64,
            "std::atomic::fetch_add_u64" => Self::AtomicFetchAddU64,
            "std::atomic::array_load_u64" => Self::AtomicArrayLoadU64,
            "std::atomic::array_store_u64" => Self::AtomicArrayStoreU64,
            "std::atomic::array_fetch_add_u64" => Self::AtomicArrayFetchAddU64,
            "std::atomic::array_len" => Self::AtomicArrayLen,
            "std::ets::insert_u64_4" => Self::EtsInsertU64_4,
            "std::ets::len" => Self::EtsLen,
            "std::ets::lookup_element_u64" => Self::EtsLookupElementU64,
            "std::ets::update_counter_u64" => Self::EtsUpdateCounterU64,
            "std::ets::update_element_u64" => Self::EtsUpdateElementU64,
            "std::ets::member_u64" => Self::EtsMemberU64,
            "std::ets::delete_u64" => Self::EtsDeleteU64,
            "std::ets::insert" => Self::EtsInsert { if_absent: false },
            "std::ets::insert_new" => Self::EtsInsert { if_absent: true },
            "std::ets::lookup" => Self::EtsLookup { term_shape_id: None },
            "std::ets::lookup_element" => Self::EtsLookupElement { term_shape_id: None },
            "std::ets::update_element" => Self::EtsUpdateElement,
            "std::ets::member" => Self::EtsMember,
            "std::ets::delete" => Self::EtsDelete,
            "std::ets::delete_object" => Self::EtsDeleteObject,
            "std::ets::tab2list" => Self::EtsTab2List { term_shape_id: None },
            "std::ets::select_filter_page" => Self::EtsSelectFilterPage { term_shape_id: None },
            "std::cache_table::get" => Self::CacheGet,
            "std::cache_table::put" => Self::CachePut,
            "std::cache_table::remove" => Self::CacheRemove,
            "std::cache_table::len" => Self::CacheLen,
            "std::cache_table::put_ex" => Self::CachePutEx,
            "std::cache_table::ttl" => Self::CacheTtl,
            "std::cache_table::touch" => Self::CacheTouch,
            "std::bag_table::insert" => Self::BagInsert { duplicate: false },
            "std::bag_table::contains" => Self::BagContains { duplicate: false },
            "std::bag_table::count" => Self::BagCount { duplicate: false },
            "std::bag_table::delete_key" => Self::BagDeleteKey { duplicate: false },
            "std::bag_table::delete_object" => Self::BagDeleteObject { duplicate: false },
            "std::bag_table::len" => Self::BagLen { duplicate: false },
            "std::bag_table::lookup" => Self::BagLookup { duplicate: false },
            "std::duplicate_bag_table::insert" => Self::BagInsert { duplicate: true },
            "std::duplicate_bag_table::contains" => Self::BagContains { duplicate: true },
            "std::duplicate_bag_table::count" => Self::BagCount { duplicate: true },
            "std::duplicate_bag_table::delete_key" => Self::BagDeleteKey { duplicate: true },
            "std::duplicate_bag_table::delete_object" => Self::BagDeleteObject { duplicate: true },
            "std::duplicate_bag_table::len" => Self::BagLen { duplicate: true },
            "std::duplicate_bag_table::lookup" => Self::BagLookup { duplicate: true },
            "std::zset_table::zadd" => Self::ZSetZadd,
            "std::zset_table::zincrby" => Self::ZSetZincrby,
            "std::zset_table::zscore" => Self::ZSetZscore,
            "std::zset_table::zrem" => Self::ZSetZrem,
            "std::zset_table::len" => Self::ZSetLen,
            "std::zset_table::zrank" => Self::ZSetZrank { reverse: false },
            "std::zset_table::zrevrank" => Self::ZSetZrank { reverse: true },
            "std::zset_table::zrange" => Self::ZSetZrange { reverse: false },
            "std::zset_table::zrevrange" => Self::ZSetZrange { reverse: true },
            "std::zset_table::zrange_by_score" => Self::ZSetZrangeByScore,
            "std::mutex::try_lock" => Self::MutexTryLock,
            "std::mutex::unlock" => Self::MutexUnlock,
            _ => Self::Generic,
        }
    }
}

enum Target {
    Nif { module: String, function: String },
    TablePoint { callee: &'static str, fast: FastTableOp },
    DirectSend { name: String, move_mask: u64, inline_scalars: Option<(u32, usize, usize)>, flat_desc: Option<Arc<super::flat_msg::FlatMsgDesc>> },
    Pattern {
        op: Arc<heap_codec::Prepared>,
        uct_term_shape_id: Option<u32>,
    },
    ConstTable(Arc<ConstTable>),
    FlatConstTable(Arc<FlatConstTable>),
    ResumableBridge {
        callee: String,
        caller_frame: crate::owned_async::FrameLocation,
    },
    NativeFramePush(crate::owned_async::FrameLocation),
    NativeFramePop,
    DirectTcpRead { reuse_slot: Option<u8> },
    DirectTcpWrite,
    DirectTcpClose,
    DirectTcpSetNodelay,
    DirectTcpConnect,
    DirectDnsResolve,
    DirectStoreGet,
    DirectStoreRead,
    DirectStorePut,
    DirectStoreAppend,
    DirectStoreRemove,
    DirectUdpSend,
    DirectUdpRecv,
    DirectWsSend,
    DirectWsRecv,
    DirectProtocol { callee: &'static str },
    DirectProc {
        callee: Arc<str>,
        fast_op: crate::owned_async::ProcFastOp,
        arg_words_len: usize,
        ret_words_len: usize,
        spawn_variant_words: Option<Box<[u16]>>,
        result_arc: Option<Arc<ValueShape>>,
    },
    DirectSleepMs,
}

pub(super) struct Call {
    target: Target,
    arguments: Vec<(ValueShape, Range<usize>)>,
    result: Option<ValueShape>,
}

// NIF argument and reply shapes are determined independently at each call site.
pub(super) type Calls = Vec<Call>;

#[inline]
pub(super) fn calls_have_resumable_bridge(calls: &Calls) -> bool {
    calls
        .iter()
        .any(|c| matches!(c.target, Target::ResumableBridge { .. }))
}

/// Derive exact pool requirements for an interned host call from its target kind
/// and typed argument/result shapes (never blindly setting all 4 pools).
pub(super) fn scan_call_pools(
    call: &Call,
    bin: &mut bool,
    vec: &mut bool,
    map: &mut bool,
    heap: &mut bool,
) {
    match &call.target {
        Target::NativeFramePush(_) | Target::NativeFramePop | Target::FlatConstTable(_) => {}
        Target::DirectTcpRead { .. }
        | Target::DirectTcpWrite
        | Target::DirectStoreGet
        | Target::DirectStoreRead
        | Target::DirectStorePut
        | Target::DirectStoreAppend
        | Target::DirectStoreRemove
        | Target::DirectUdpSend
        | Target::DirectUdpRecv
        | Target::DirectWsSend => {
            *bin = true;
        }
        Target::DirectWsRecv => {
            *bin = true;
            *vec = true;
        }
        Target::DirectProtocol { .. } => {
            *bin = true;
            *vec = true;
            *map = true;
            *heap = true;
        }
        Target::DirectDnsResolve => {
            *vec = true;
        }
        Target::DirectTcpClose | Target::DirectTcpSetNodelay | Target::DirectTcpConnect | Target::DirectSleepMs => {}
        Target::ConstTable(_) | Target::DirectSend { .. } | Target::TablePoint { .. } | Target::DirectProc { .. } => {
            for (shape, _) in &call.arguments {
                super::scan_shape_pools(shape, bin, vec, map, heap);
            }
            if let Some(res) = &call.result {
                super::scan_shape_pools(res, bin, vec, map, heap);
            }
        }
        Target::Pattern { .. } => {
            *heap = true;
            for (shape, _) in &call.arguments {
                super::scan_shape_pools(shape, bin, vec, map, heap);
            }
            if let Some(res) = &call.result {
                super::scan_shape_pools(res, bin, vec, map, heap);
            }
        }
        Target::Nif { .. } | Target::ResumableBridge { .. } => {
            *bin = true;
            *vec = true;
            *map = true;
            *heap = true;
        }
    }
}

pub(super) fn recognizes(name: &str) -> bool {
    crate::nif::parse_nif_callee(name).is_some()
        || celc_async_mir::owned::table_point_callee(name).is_some()
        || celc_async_mir::owned::inline_proc_callee(name).is_some()
        || celc_async_mir::owned::is_direct_send(name)
        || matches!(
            celc_async_mir::owned::inline_packet4_callee(name),
            Some(
                celc_async_mir::builtins::TCP_READ
                    | celc_async_mir::builtins::TCP_WRITE
                    | celc_async_mir::builtins::TCP_CLOSE
                    | celc_async_mir::builtins::TCP_SET_NODELAY
                    | celc_async_mir::builtins::TCP_CONNECT
                    | celc_async_mir::builtins::DNS_RESOLVE
                    | celc_async_mir::builtins::STORE_GET
                    | celc_async_mir::builtins::STORE_READ
                    | celc_async_mir::builtins::STORE_PUT
                    | celc_async_mir::builtins::STORE_APPEND
                    | celc_async_mir::builtins::STORE_REMOVE
                    | celc_async_mir::builtins::UDP_SEND
                    | celc_async_mir::builtins::UDP_RECV
                    | celc_async_mir::builtins::WS_SEND
                    | celc_async_mir::builtins::WS_RECV
                    | celc_async_mir::builtins::HTTP2_REQUEST
                    | celc_async_mir::builtins::HTTP2_REQUEST_TIMEOUT
                    | celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST
                    | celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST_TIMEOUT
                    | celc_async_mir::builtins::HTTP2_READ_REQUEST
                    | celc_async_mir::builtins::HTTP2_READ_REQUEST_TIMEOUT
                    | celc_async_mir::builtins::HTTP2_RESPOND
                    | celc_async_mir::builtins::HTTP2_RESPOND_TIMEOUT
                    | celc_async_mir::builtins::HTTP3_REQUEST
                    | celc_async_mir::builtins::HTTP3_REQUEST_TIMEOUT
                    | celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST
                    | celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST_TIMEOUT
                    | celc_async_mir::builtins::HTTP3_READ_REQUEST
                    | celc_async_mir::builtins::HTTP3_READ_REQUEST_TIMEOUT
                    | celc_async_mir::builtins::HTTP3_RESPOND
                    | celc_async_mir::builtins::HTTP3_RESPOND_TIMEOUT
                    | celc_async_mir::builtins::SLEEP_MS
            )
        )
        || celc_mir::const_table::is_const_table(name)
        || (heap_codec::is_builtin(name) && super::heap_cells::classify_heap_intrinsic(name).is_none())
}

fn shape_contains_binary(shape: &ValueShape) -> bool {
    match shape {
        ValueShape::Binary => true,
        ValueShape::Vector(inner)
        | ValueShape::Map(inner)
        | ValueShape::Array(inner, _)
        | ValueShape::Slice(inner)
        | ValueShape::Option(inner) => shape_contains_binary(inner),
        ValueShape::Result(ok, err) => shape_contains_binary(ok) || shape_contains_binary(err),
        ValueShape::Struct { name, fields } => {
            name.starts_with("__cel_owned_")
                || name.starts_with("__cel_heap_")
                || fields.iter().any(|(_, s)| shape_contains_binary(s))
        }
        ValueShape::Enum { variants, .. } => variants
            .iter()
            .any(|(_, s)| s.as_ref().is_some_and(shape_contains_binary)),
        _ => false,
    }
}

fn can_reuse_tcp_read_slot(function: &Function) -> bool {
    if function.kinds.iter().any(|s| matches!(s, ValueShape::Vector(_) | ValueShape::Map(_))) {
        return false;
    }
    if function.signature.result.as_ref().is_some_and(shape_contains_binary) {
        return false;
    }
    for block in &function.blocks {
        for op in &block.operations {
            match op {
                celc_mir::nested::Op::Phi { dest, .. } => {
                    if function.kinds.get(dest.0).is_some_and(shape_contains_binary) {
                        return false;
                    }
                }
                celc_mir::nested::Op::Record { fields, .. } => {
                    if fields.iter().any(|r| function.kinds.get(r.0).is_some_and(shape_contains_binary)) {
                        return false;
                    }
                }
                celc_mir::nested::Op::Call { name, .. } | celc_mir::nested::Op::CallUnit { name, .. }
                    if !recognizes(name)
                        || celc_async_mir::owned::is_direct_send(name)
                        || celc_async_mir::owned::table_point_callee(name).is_some()
                        || celc_async_mir::owned::inline_proc_callee(name).is_some() =>
                {
                    return false;
                }
                _ => {}
            }
        }
    }
    true
}

fn inline_scalar_tag(shape: &ValueShape) -> Option<u32> {
    match shape {
        ValueShape::U64 => Some(crate::owned_async::InlineScalars::TAG_U64),
        ValueShape::I64 => Some(crate::owned_async::InlineScalars::TAG_I64),
        ValueShape::Bool => Some(crate::owned_async::InlineScalars::TAG_BOOL),
        _ => None,
    }
}

fn compute_inline_scalars(arguments: &[(ValueShape, Range<usize>)]) -> Option<(u32, usize, usize)> {
    let (_, payload) = arguments.split_first()?;
    match payload {
        [] => None,
        [(shape, range)] => {
            if let ValueShape::Struct { fields, .. } = shape {
                if !super::is_heap_carrier(shape) && !super::is_json_shape(shape) && !fields.is_empty() && fields.len() <= 4 && range.len() == fields.len() {
                    let mut meta = (fields.len() as u32) | (1u32 << 3);
                    for (i, (_, fs)) in fields.iter().enumerate() {
                        let tag = inline_scalar_tag(fs)?;
                        meta |= tag << (4 + i * 2);
                    }
                    return Some((meta, range.start, fields.len()));
                }
            }
            let tag = inline_scalar_tag(shape)?;
            if range.len() == 1 {
                Some((1u32 | (tag << 4), range.start, 1))
            } else {
                None
            }
        }
        many if many.len() <= 4 => {
            let start = many[0].1.start;
            let mut meta = many.len() as u32;
            for (i, (shape, range)) in many.iter().enumerate() {
                let tag = inline_scalar_tag(shape)?;
                if range.start != start + i || range.len() != 1 {
                    return None;
                }
                meta |= tag << (4 + i * 2);
            }
            Some((meta, start, many.len()))
        }
        _ => None,
    }
}

pub(super) fn intern(calls: &mut Calls, name: &str, function: &Function,
    args: &[Reg], dest: Option<Reg>, move_mask: u64) -> Result<u32, String> {
    let mut offset = 0usize;
    let arguments = args.iter().map(|arg| {
        let shape = &function.kinds[arg.0];
        let width = ShapeLayout::of(shape).ok_or("unsupported host argument")?.slots.len();
        let start = offset;
        offset = offset.checked_add(width).ok_or("host argument width overflow")?;
        Ok((shape.clone(), start..offset))
    }).collect::<Result<Vec<_>, String>>()?;
    let result = dest.map(|r| function.kinds[r.0].clone());
    let ret_words_len = match &result {
        Some(shape) => ShapeLayout::of(shape).ok_or("unsupported host result")?.slots.len(),
        None => 0,
    };
    let target = if let Some((module, function)) = crate::nif::parse_nif_callee(name) {
        Target::Nif { module: module.to_owned(), function: function.to_owned() }
    } else if let Some(callee) = celc_async_mir::owned::table_point_callee(name) {
        Target::TablePoint { callee, fast: FastTableOp::classify(callee) }
    } else if let Some(callee) = celc_async_mir::owned::inline_proc_callee(name) {
        let fast_op = crate::owned_async::ProcFastOp::classify(callee);
        let spawn_variant_words = match fast_op {
            crate::owned_async::ProcFastOp::SpawnFn
            | crate::owned_async::ProcFastOp::SpawnLinkFn
            | crate::owned_async::ProcFastOp::SpawnMonitorFn
            | crate::owned_async::ProcFastOp::GsStartMonitor => arguments.first().and_then(|(s, _)| {
                let ValueShape::Enum { variants, .. } = s else { return None; };
                variants
                    .iter()
                    .map(|(_, p)| match p {
                        None => Some(1u16),
                        Some(ps) => u16::try_from(1 + super::enum_variant_inline_slots_in(variants, ps)?).ok(),
                    })
                    .collect::<Option<Vec<u16>>>()
                    .map(Vec::into_boxed_slice)
            }),
            crate::owned_async::ProcFastOp::GsStart => arguments.get(1).and_then(|(s, _)| {
                let ValueShape::Enum { variants, .. } = s else { return None; };
                variants
                    .iter()
                    .map(|(_, p)| match p {
                        None => Some(2u16),
                        Some(ps) => u16::try_from(2 + super::enum_variant_inline_slots_in(variants, ps)?).ok(),
                    })
                    .collect::<Option<Vec<u16>>>()
                    .map(Vec::into_boxed_slice)
            }),
            _ => None,
        };
        Target::DirectProc {
            callee: Arc::from(callee),
            fast_op,
            arg_words_len: offset,
            ret_words_len,
            spawn_variant_words,
            result_arc: result.as_ref().map(|s| Arc::new(s.clone())),
        }
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::SLEEP_MS) {
        Target::DirectSleepMs
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::TCP_READ) {
        let reuse_slot = if can_reuse_tcp_read_slot(function) {
            let existing = calls.iter().filter(|c| matches!(c.target, Target::DirectTcpRead { reuse_slot: Some(_) })).count();
            (existing < 4).then_some(existing as u8)
        } else {
            None
        };
        Target::DirectTcpRead { reuse_slot }
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::TCP_WRITE) {
        Target::DirectTcpWrite
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::TCP_CLOSE) {
        Target::DirectTcpClose
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::TCP_SET_NODELAY) {
        Target::DirectTcpSetNodelay
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::TCP_CONNECT) {
        Target::DirectTcpConnect
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::DNS_RESOLVE) {
        Target::DirectDnsResolve
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::STORE_GET) {
        Target::DirectStoreGet
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::STORE_READ) {
        Target::DirectStoreRead
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::STORE_PUT) {
        Target::DirectStorePut
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::STORE_APPEND) {
        Target::DirectStoreAppend
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::STORE_REMOVE) {
        Target::DirectStoreRemove
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::UDP_SEND) {
        Target::DirectUdpSend
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::UDP_RECV) {
        Target::DirectUdpRecv
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::WS_SEND) {
        Target::DirectWsSend
    } else if celc_async_mir::owned::inline_packet4_callee(name) == Some(celc_async_mir::builtins::WS_RECV) {
        Target::DirectWsRecv
    } else if let Some(callee) = celc_async_mir::owned::inline_packet4_callee(name).filter(|c| {
        matches!(
            *c,
            celc_async_mir::builtins::HTTP2_REQUEST
                | celc_async_mir::builtins::HTTP2_REQUEST_TIMEOUT
                | celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST
                | celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST_TIMEOUT
                | celc_async_mir::builtins::HTTP2_READ_REQUEST
                | celc_async_mir::builtins::HTTP2_READ_REQUEST_TIMEOUT
                | celc_async_mir::builtins::HTTP2_RESPOND
                | celc_async_mir::builtins::HTTP2_RESPOND_TIMEOUT
                | celc_async_mir::builtins::HTTP3_REQUEST
                | celc_async_mir::builtins::HTTP3_REQUEST_TIMEOUT
                | celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST
                | celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST_TIMEOUT
                | celc_async_mir::builtins::HTTP3_READ_REQUEST
                | celc_async_mir::builtins::HTTP3_READ_REQUEST_TIMEOUT
                | celc_async_mir::builtins::HTTP3_RESPOND
                | celc_async_mir::builtins::HTTP3_RESPOND_TIMEOUT
        )
    }) {
        Target::DirectProtocol { callee }
    } else if celc_async_mir::owned::is_direct_send(name) {
        let inline_scalars = compute_inline_scalars(&arguments);
        let flat_desc = if inline_scalars.is_none() {
            arguments.split_first().and_then(|(_, payload)| super::flat_msg::FlatMsgDesc::compile(payload))
        } else {
            None
        };
        Target::DirectSend { name: name.to_owned(), move_mask, inline_scalars, flat_desc }
    } else if let Some(table) = function.const_table(name).cloned() {
        if let Some(flat) = table.jit_encoding(FlatConstTable::try_from) {
            Target::FlatConstTable(flat)
        } else {
            Target::ConstTable(table)
        }
    } else {
        Target::Pattern {
            op: heap_codec::prepared(name)?,
            uct_term_shape_id: None,
        }
    };
    let index = u32::try_from(calls.len()).map_err(|_| "too many host calls")?;
    calls.push(Call { target, arguments, result });
    Ok(index)
}

pub(super) fn bind_uct_term_shapes(
    calls: &mut Calls,
    ops: &mut super::host_heap::Operations,
) {
    for call in calls.iter_mut() {
        match &mut call.target {
            Target::Pattern { op, uct_term_shape_id } if matches!(op.operation_code(), 11 | 12) => {
                if let Some(ValueShape::Result(ok_shape, _)) = call.result.as_ref() {
                    if super::host_heap::is_std_term_shape(ok_shape) {
                        *uct_term_shape_id = Some(super::host_heap::intern_shape_id(ops, ok_shape));
                    }
                }
            }
            Target::TablePoint {
                fast: FastTableOp::EtsLookup { term_shape_id }
                    | FastTableOp::EtsLookupElement { term_shape_id },
                ..
            } => {
                if let Some(ValueShape::Result(ok_shape, _)) = call.result.as_ref() {
                    if let ValueShape::Option(elem_shape) = ok_shape.as_ref() {
                        if super::host_heap::is_std_term_shape(elem_shape) {
                            *term_shape_id = Some(super::host_heap::intern_shape_id(ops, elem_shape));
                        }
                    }
                }
            }
            Target::TablePoint {
                fast: FastTableOp::EtsTab2List { term_shape_id },
                ..
            } => {
                if let Some(ValueShape::Result(ok_shape, _)) = call.result.as_ref() {
                    if let ValueShape::Vector(elem_shape) = ok_shape.as_ref() {
                        if super::host_heap::is_std_term_shape(elem_shape) {
                            *term_shape_id = Some(super::host_heap::intern_shape_id(ops, elem_shape));
                        }
                    }
                }
            }
            Target::TablePoint {
                fast: FastTableOp::EtsSelectFilterPage { term_shape_id },
                ..
            } => {
                if let Some(ValueShape::Result(ok_shape, _)) = call.result.as_ref() {
                    if let ValueShape::Struct { fields, .. } = ok_shape.as_ref() {
                        if let Some((_, ValueShape::Vector(elem_shape))) = fields.first() {
                            if super::host_heap::is_std_term_shape(elem_shape) {
                                *term_shape_id = Some(super::host_heap::intern_shape_id(ops, elem_shape));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn intern_resumable_bridge(
    calls: &mut Calls,
    name: &str,
    function: &Function,
    block_idx: usize,
    op_idx: usize,
    args: &[Reg],
    dest: Option<Reg>,
) -> Result<u32, String> {
    let mut offset = 0usize;
    let arguments = args.iter().map(|arg| {
        let shape = &function.kinds[arg.0];
        let width = ShapeLayout::of(shape).ok_or("unsupported bridge argument")?.slots.len();
        let start = offset;
        offset = offset.checked_add(width).ok_or("bridge argument width overflow")?;
        Ok((shape.clone(), start..offset))
    }).collect::<Result<Vec<_>, String>>()?;
    let result = dest.map(|r| function.kinds[r.0].clone());
    let loc = function.location(block_idx, op_idx);
    let caller_frame = crate::owned_async::FrameLocation {
        function: crate::service_events::clipped(&function.name, 512),
        segment: 0,
        waiting_for: None,
        block: Some(block_idx),
        operation: Some(op_idx + 1),
        precision: "continuation",
        file: function.file.clone(),
        line: loc.map(|l| l.line),
        column: loc.map(|l| l.column),
    };
    let index = u32::try_from(calls.len()).map_err(|_| "too many host calls")?;
    calls.push(Call {
        target: Target::ResumableBridge { callee: name.to_owned(), caller_frame },
        arguments,
        result,
    });
    Ok(index)
}

pub(super) fn intern_native_frame_push(
    calls: &mut Calls,
    function: &Function,
    block_idx: usize,
    op_idx: usize,
) -> Result<u32, String> {
    let loc = function.location(block_idx, op_idx);
    let caller_frame = crate::owned_async::FrameLocation {
        function: crate::service_events::clipped(&function.name, 512),
        segment: 0,
        waiting_for: None,
        block: Some(block_idx),
        operation: Some(op_idx + 1),
        precision: "continuation",
        file: function.file.clone(),
        line: loc.map(|l| l.line),
        column: loc.map(|l| l.column),
    };
    let index = u32::try_from(calls.len()).map_err(|_| "too many host calls")?;
    calls.push(Call {
        target: Target::NativeFramePush(caller_frame),
        arguments: Vec::new(),
        result: None,
    });
    Ok(index)
}

pub(super) fn intern_native_frame_pop(calls: &mut Calls) -> Result<u32, String> {
    if let Some(pos) = calls.iter().position(|c| matches!(c.target, Target::NativeFramePop)) {
        return u32::try_from(pos).map_err(|_| "too many host calls".into());
    }
    let index = u32::try_from(calls.len()).map_err(|_| "too many host calls")?;
    calls.push(Call {
        target: Target::NativeFramePop,
        arguments: Vec::new(),
        result: None,
    });
    Ok(index)
}

fn nif_argument<'a>(ctx: &'a JitContext, shape: &ValueShape, range: Range<usize>) -> Result<Argument<'a>, Fault> {
    let invalid = || Fault::InvalidPlan("invalid NIF argument".into());
    let word = *ctx.arg_slots.get(range).and_then(|slots|slots.first()).ok_or_else(invalid)?;
    Ok(match shape {
        ValueShape::I64 => Argument::I64(word as i64),
        ValueShape::U64 => Argument::U64(word),
        ValueShape::Narrow(kind) if kind.signed() => Argument::I64(word as i64),
        ValueShape::Narrow(_) => Argument::U64(word),
        ValueShape::Float(super::FloatKind::F64) => Argument::F64(word),
        ValueShape::Bool => Argument::Bool(word != 0),
        ValueShape::Text | ValueShape::HeapText => Argument::String(super::text::resolve_str(ctx,word).ok_or_else(invalid)?),
        ValueShape::Binary => Argument::Binary(super::binary::binary_slice_headers(&ctx.binary_headers, word as usize).ok_or_else(invalid)?),
        _ => return Err(Fault::InvalidPlan("unsupported NIF argument type".into())),
    })
}

fn execute(ctx: &mut JitContext, call: &Call) -> Result<(), u8> {
    match &call.target {
        Target::NativeFramePush(loc) => {
            ctx.native_frames.push(loc.clone());
            return Ok(());
        }
        Target::NativeFramePop => {
            ctx.native_frames.pop();
            return Ok(());
        }
        _ => {}
    }
    let invalid = FAULT_INVALID_VALUE as u8;
    if let Target::DirectSend { inline_scalars, .. } = &call.target {
        // Match `owned_async::FrameHost::before` and `actor_send_loop` (1 fuel/send)
        // instead of charging heavy codec preflight + walking payloads twice.
        // Debit before reading `ctx.table_point_host` since `jit_safepoint` may yield
        // and rebind transient host pointers on resume.
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let control = super::jit_safepoint(ctx);
            if control != 0 {
                return Err(control);
            }
        }
        if inline_scalars.is_none() {
            ctx.sync_text_fast();
            super::vec::sync_all_vec_lens(ctx);
            super::binary::sync_all_binary_lens(ctx);
        }
    } else {
        ctx.sync_text_fast();
        super::vec::sync_all_vec_lens(ctx);
        super::binary::sync_all_binary_lens(ctx);
        if !matches!(call.target, Target::ResumableBridge { .. }) {
            let mut bytes = 0usize;
            let mut work = 0u64;
            for (shape, range) in &call.arguments {
                let slots = ctx.arg_slots.get(range.clone()).ok_or(invalid)?;
                let (size, cost) = codecs::measure(ctx, shape, slots).ok_or(invalid)?;
                bytes = bytes.saturating_add(size);
                work = work.saturating_add(cost);
            }
            codecs::preflight(ctx, None, bytes, work)?;
        }
    }
    let result = match &call.target {
        Target::Nif { module, function } => {
            let args = call.arguments.iter().map(|(shape,range)|nif_argument(ctx,shape,range.clone()));
            let fixed = if call.result.is_some() {size_of::<super::Value>()} else {0};
            let limit = ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes).saturating_sub(fixed);
            nif::invoke_bounded(module, function, args, limit).map_err(|fault|match fault {
                Fault::MemoryExceeded => FAULT_MEMORY as u8,
                Fault::InvalidPlan(message) => {ctx.codec_error=Some(message); FAULT_HOST_CALL as u8}
                _ => invalid,
            })?
        }
        Target::TablePoint { callee, .. } => {
            if *callee == "std::atomic::close" {
                if let Some(&id) = ctx.arg_slots.first() {
                    ctx.invalidate_atomic_cache_id(id);
                }
            }
            let Some(host) = ctx.table_point_host else {
                ctx.codec_error = Some(format!("table point host not attached for {callee}"));
                return Err(FAULT_HOST_CALL as u8);
            };
            let mut stack_args = [super::Value::None, super::Value::None, super::Value::None];
            let argc = call.arguments.len();
            let mut heap_args;
            let args_slice: &mut [super::Value] = if argc <= 3 {
                for (slot, (shape, range)) in stack_args[..argc].iter_mut().zip(&call.arguments) {
                    let (value, _) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]).ok_or(invalid)?;
                    *slot = value;
                }
                &mut stack_args[..argc]
            } else {
                heap_args = Vec::with_capacity(argc);
                for (shape, range) in &call.arguments {
                    let (value, _) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]).ok_or(invalid)?;
                    heap_args.push(value);
                }
                &mut heap_args[..]
            };
            match host.table_point(callee, args_slice, call.result.as_ref()) {
                Ok(Some(reply)) => Some(reply),
                Ok(None) => {
                    ctx.codec_error = Some(format!("table point {callee} deferred by host"));
                    return Err(FAULT_HOST_CALL as u8);
                }
                Err(Fault::MemoryExceeded) => return Err(FAULT_MEMORY as u8),
                Err(Fault::InvalidPlan(message)) | Err(Fault::InvalidValue(message)) => {
                    ctx.codec_error = Some(message);
                    return Err(FAULT_HOST_CALL as u8);
                }
                Err(_) => return Err(invalid),
            }
        }
        Target::DirectSend { name, move_mask, inline_scalars, flat_desc } => {
            let Some(host) = ctx.table_point_host else {
                ctx.codec_error = Some("local Actor driver is not attached".into());
                return Err(FAULT_HOST_CALL as u8);
            };
            let Some((recv_arg, payload_args)) = call.arguments.split_first() else {
                ctx.codec_error = Some("send needs ActorRef".into());
                return Err(FAULT_HOST_CALL as u8);
            };
            let recv_slots = &ctx.arg_slots[recv_arg.1.clone()];
            if recv_slots.len() != 2 {
                ctx.codec_error = Some("invalid send ActorRef".into());
                return Err(FAULT_HOST_CALL as u8);
            }
            let (domain, slot) = (recv_slots[0], recv_slots[1]);
            let send_opts = crate::owned_async::Options {
                deadline: if ctx.has_deadline { Some(ctx.deadline) } else { None },
                cancel: None,
                max_depth: ctx.max_depth as usize,
                max_memory_bytes: ctx.max_memory_bytes,
                max_output_bytes: ctx.max_output_bytes,
                shared: None,
                shared_output: None,
            };
            if let Some((meta, start, len)) = *inline_scalars {
                let mut values = [0u64; 4];
                values[..len].copy_from_slice(&ctx.arg_slots[start..start + len]);
                let scalars = crate::owned_async::InlineScalars { meta, values };
                match host.send_inline_scalars(name, domain, slot, scalars, &send_opts) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {
                        match host.send_inline(name, domain, slot, scalars.into_direct_args(), &send_opts) {
                            Ok(()) => return Ok(()),
                            Err(Fault::MemoryExceeded) => return Err(FAULT_MEMORY as u8),
                            Err(Fault::InvalidPlan(message)) | Err(Fault::InvalidValue(message)) => {
                                ctx.codec_error = Some(message);
                                return Err(FAULT_HOST_CALL as u8);
                            }
                            Err(_) => return Err(invalid),
                        }
                    }
                    Err(Fault::MemoryExceeded) => return Err(FAULT_MEMORY as u8),
                    Err(Fault::InvalidPlan(message)) | Err(Fault::InvalidValue(message)) => {
                        ctx.codec_error = Some(message);
                        return Err(FAULT_HOST_CALL as u8);
                    }
                    Err(_) => return Err(invalid),
                }
            }
            if let Some(desc) = flat_desc {
                if let Some(payload) = super::flat_msg::FlatJitPayload::pack_with_refill(ctx, desc, payload_args, || host.take_recycled_flat(domain, slot)) {
                    if (move_mask & (1u64 << 1)) != 0 {
                        if let [(shape, range)] = payload_args {
                            if let Some(&h) = ctx.arg_slots.get(range.start) {
                                let h = h as usize;
                                match shape {
                                    ValueShape::Map(_) => {
                                        if h + 1 == ctx.maps.len() {
                                            ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
                                            if let Some(map) = ctx.maps.pop() {
                                                ctx.map_scalar_headers.pop();
                                                if map.is_unique() && !matches!(map, super::map::JitMap::Host { .. }) {
                                                    let bytes = map.estimated_bytes();
                                                    ctx.heap_bytes = ctx.heap_bytes.saturating_sub(bytes);
                                                }
                                                if ctx.recycled_multi_map.is_none() {
                                                    if let super::map::JitMap::Multi { mut entries, .. } = map {
                                                        if let Some(table) = Arc::get_mut(&mut entries) {
                                                            table.clear_keep_cap();
                                                            ctx.recycled_multi_map = Some(entries);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    ValueShape::Vector(_)
                                        if h + 1 == ctx.vecs.len()
                                            && ctx.scratch_vec_handle != h as u64
                                            && ctx.scratch_vec_handle2 != h as u64 =>
                                    {
                                        ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
                                        if let Some(v) = ctx.vecs.pop() {
                                            ctx.vec_headers.pop();
                                            if let super::vec::VecStorage::Owned(mut data) = v.data {
                                                let bytes = data.capacity().saturating_mul(8);
                                                ctx.heap_bytes = ctx.heap_bytes.saturating_sub(bytes);
                                                if ctx.recycled_vec.is_none() && data.capacity() <= 256 {
                                                    data.clear();
                                                    ctx.recycled_vec = Some(data);
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    match host.send_inline_flat(name, domain, slot, payload, &send_opts) {
                        Ok(None) => return Ok(()),
                        Ok(Some(payload)) => {
                            match host.send_inline(name, domain, slot, payload.into_direct_args(), &send_opts) {
                                Ok(()) => return Ok(()),
                                Err(Fault::MemoryExceeded) => return Err(FAULT_MEMORY as u8),
                                Err(Fault::InvalidPlan(message)) | Err(Fault::InvalidValue(message)) => {
                                    ctx.codec_error = Some(message);
                                    return Err(FAULT_HOST_CALL as u8);
                                }
                                Err(_) => return Err(invalid),
                            }
                        }
                        Err(Fault::MemoryExceeded) => return Err(FAULT_MEMORY as u8),
                        Err(Fault::InvalidPlan(message)) | Err(Fault::InvalidValue(message)) => {
                            ctx.codec_error = Some(message);
                            return Err(FAULT_HOST_CALL as u8);
                        }
                        Err(_) => return Err(invalid),
                    }
                }
            }
            let mut reclaim_map: Option<usize> = None;
            let mut reclaim_vec: Option<usize> = None;
            let payload = match payload_args {
                [] => crate::owned_async::DirectArgs::Empty,
                [(shape, range)] => {
                    let slots = &ctx.arg_slots[range.clone()];
                    let (value, _) = decode_entry_value(ctx, shape, slots).ok_or(invalid)?;
                    if (move_mask & (1u64 << 1)) != 0 {
                        match shape {
                            ValueShape::Map(_) => if let Some(&h) = slots.first() { reclaim_map = Some(h as usize); },
                            ValueShape::Vector(_) => if let Some(&h) = slots.first() { reclaim_vec = Some(h as usize); },
                            _ => {}
                        }
                    }
                    crate::owned_async::DirectArgs::One(value)
                }
                many => {
                    let mut values = Vec::with_capacity(many.len());
                    for (i, (shape, range)) in many.iter().enumerate() {
                        let slots = &ctx.arg_slots[range.clone()];
                        let (value, _) = decode_entry_value(ctx, shape, slots).ok_or(invalid)?;
                        let arg_idx = i + 1;
                        if arg_idx < 64 && (move_mask & (1u64 << arg_idx)) != 0 {
                            match shape {
                                ValueShape::Map(_) => if let Some(&h) = slots.first() { reclaim_map = Some(h as usize); },
                                ValueShape::Vector(_) => if let Some(&h) = slots.first() { reclaim_vec = Some(h as usize); },
                                _ => {}
                            }
                        }
                        values.push(value);
                    }
                    crate::owned_async::DirectArgs::Many(values)
                }
            };
            if let Some(h) = reclaim_map {
                if h + 1 == ctx.maps.len() {
                    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
                    if let Some(map) = ctx.maps.pop() {
                        ctx.map_scalar_headers.pop();
                        if map.is_unique() && !matches!(map, super::map::JitMap::Host { .. }) {
                            let bytes = map.estimated_bytes();
                            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(bytes);
                        }
                        if ctx.recycled_multi_map.is_none() {
                            if let super::map::JitMap::Multi { mut entries, .. } = map {
                                if let Some(table) = Arc::get_mut(&mut entries) {
                                    table.clear_keep_cap();
                                    ctx.recycled_multi_map = Some(entries);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(h) = reclaim_vec {
                if h + 1 == ctx.vecs.len()
                    && ctx.scratch_vec_handle != h as u64
                    && ctx.scratch_vec_handle2 != h as u64
                {
                    ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(ctx.heap_bytes);
                    if let Some(v) = ctx.vecs.pop() {
                        ctx.vec_headers.pop();
                        if let super::vec::VecStorage::Owned(mut data) = v.data {
                            let bytes = data.capacity().saturating_mul(8);
                            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(bytes);
                            if ctx.recycled_vec.is_none() && data.capacity() > 0 && data.capacity() <= 256 {
                                data.clear();
                                ctx.recycled_vec = Some(data);
                            }
                        }
                    }
                }
            }
            match host.send_inline(name, domain, slot, payload, &send_opts) {
                Ok(()) => None,
                Err(Fault::MemoryExceeded) => return Err(FAULT_MEMORY as u8),
                Err(Fault::InvalidPlan(message)) | Err(Fault::InvalidValue(message)) => {
                    ctx.codec_error = Some(message);
                    return Err(FAULT_HOST_CALL as u8);
                }
                Err(_) => return Err(invalid),
            }
        }
        Target::ConstTable(table) => {
            let (shape, range) = call.arguments.first().ok_or(invalid)?;
            let word = *ctx.arg_slots.get(range.clone()).and_then(|s| s.first()).ok_or(invalid)?;
            let found = match shape {
                ValueShape::I64 => table.lookup_i128(i128::from(word as i64)),
                ValueShape::U64 => table.lookup_i128(i128::from(word)),
                ValueShape::Narrow(kind) if kind.signed() => table.lookup_i128(i128::from(word as i64)),
                ValueShape::Narrow(_) => table.lookup_i128(i128::from(word)),
                ValueShape::Atom => {
                    let atom = super::lookup_atom(word).ok_or(invalid)?;
                    table.lookup_atom_id(atom)
                }
                _ => return Err(invalid),
            };
            let Some(val) = found else {
                return Err(super::FAULT_TRAP as u8);
            };
            Some(val.clone())
        }
        Target::FlatConstTable(_)
        | Target::DirectTcpRead { .. }
        | Target::DirectTcpWrite
        | Target::DirectTcpClose
        | Target::DirectTcpSetNodelay
        | Target::DirectTcpConnect
        | Target::DirectDnsResolve
        | Target::DirectStoreGet
        | Target::DirectStoreRead
        | Target::DirectStorePut
        | Target::DirectStoreAppend
        | Target::DirectStoreRemove
        | Target::DirectUdpSend
        | Target::DirectUdpRecv
        | Target::DirectWsSend
        | Target::DirectWsRecv
        | Target::DirectProtocol { .. }
        | Target::DirectProc { .. }
        | Target::DirectSleepMs => {
            unreachable!("handled in invoke fast path")
        }
        Target::Pattern { op, uct_term_shape_id } => {
            let op_code = op.operation_code();
            if matches!(op_code, 10 | 12) {
                if let Some(res) = try_fast_uct_pattern(ctx, call, op_code, *uct_term_shape_id) {
                    return res;
                }
            }
            let mut args = Vec::with_capacity(call.arguments.len());
            for (shape, range) in &call.arguments {
                let (value, _) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]).ok_or(invalid)?;
                args.push(value);
            }
            let refs = args.iter().collect::<Vec<_>>();
            let out = if matches!(op_code, 10..=12) {
                op.execute_lazy(&refs)
            } else {
                op.execute(&refs)
            };
            Some(out.map_err(|msg| { ctx.codec_error = Some(msg); FAULT_CODEC as u8 })?)
        }
        Target::ResumableBridge { callee, caller_frame } => {
            let Some(host) = ctx.resumable_host else {
                ctx.codec_error = Some(format!("resumable host not attached for {callee}"));
                return Err(FAULT_HOST_CALL as u8);
            };
            ctx.sync_pure_heap_bytes();
            let tail = (ctx.slice_granted as i128 - ctx.slice_fuel as i128).max(0) as u64;
            ctx.slice_granted = 0;
            ctx.slice_fuel = 0;
            ctx.fuel_used = ctx.fuel_used.saturating_add(tail);
            let avail_depth = ctx.call_rem_depth as usize;
            if avail_depth == 0 {
                return Err(super::FAULT_DEPTH as u8);
            }
            let mut args = Vec::with_capacity(call.arguments.len());
            for (shape, range) in &call.arguments {
                let (value, _) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]).ok_or(invalid)?;
                args.push(value);
            }
            let base_mem = ctx.heap_bytes;
            let callee_options = crate::eval::Options {
                max_depth: avail_depth,
                max_memory_bytes: ctx.max_memory_bytes.saturating_sub(base_mem),
                max_output_bytes: ctx.max_output_bytes.saturating_sub(ctx.output.len()),
                cancel: ctx.cancel.cloned(),
                deadline: ctx.has_deadline.then_some(ctx.deadline),
            };
            ctx.used_resumable_bridge = true;
            let mut caller_frames = ctx.native_frames.clone();
            caller_frames.push(caller_frame.clone());
            let outcome = host.call_resumable(callee, &args, callee_options, caller_frames);
            if !outcome.output.is_empty() {
                let needed = ctx.output.len().saturating_add(outcome.output.len());
                if needed > ctx.max_output_bytes {
                    return Err(super::FAULT_OUTPUT as u8);
                }
                if !super::map::check_mem(ctx, outcome.output.len()) {
                    return Err(FAULT_MEMORY as u8);
                }
                ctx.output.extend_from_slice(&outcome.output);
            }
            ctx.fuel_used = ctx.fuel_used.saturating_add(outcome.stats.fuel_used);
            let next_slice = if ctx.quantum_limit != u64::MAX {
                ctx.quantum_limit.saturating_sub(ctx.fuel_used).min(super::FUEL_SLICE as u64) as i64
            } else {
                super::FUEL_SLICE
            };
            ctx.slice_granted = next_slice;
            ctx.slice_fuel = next_slice;
            let reached_rem = ctx.call_rem_depth.saturating_sub(outcome.stats.max_depth as u64);
            ctx.peak_depth = ctx.peak_depth.min(reached_rem);
            ctx.peak_heap_bytes = ctx.peak_heap_bytes.max(base_mem.saturating_add(outcome.stats.peak_memory_bytes));
            if let Some(error) = outcome.error {
                ctx.bridge_error = Some(error);
                return Err(super::FAULT_BRIDGE as u8);
            }
            outcome.reply
        }
        Target::NativeFramePush(_) | Target::NativeFramePop => unreachable!(),
    };
    match (&call.result, result) {
        (None, None) => {},
        (Some(shape), Some(value)) => {
            let skip_validate = matches!(&call.target, Target::Pattern { op, .. } if matches!(op.operation_code(), 10..=12));
            if !skip_validate {
                shape.validate_value(&value).map_err(|e| { ctx.codec_error = Some(e.0); FAULT_CODEC as u8 })?;
            }
            let bytes = crate::eval::typed_logical_bytes(&value, shape).map_err(|_| FAULT_MEMORY as u8)?;
            if bytes > ctx.max_memory_bytes.saturating_sub(ctx.heap_bytes) { return Err(FAULT_MEMORY as u8); }
            match value {
                super::Value::U64(n) => { ctx.ret_slots[0] = n; }
                super::Value::I64(n) => { ctx.ret_slots[0] = n as u64; }
                super::Value::Bool(b) => { ctx.ret_slots[0] = u64::from(b); }
                super::Value::Text(text) => {
                    if !super::map::check_mem(ctx,text.capacity()) {return Err(FAULT_MEMORY as u8);}
                    ctx.ret_slots[0]=ctx.texts.len() as u64;
                    ctx.texts.push(text);
                }
                super::Value::Bytes(bytes) => {
                    if !super::map::check_mem(ctx,bytes.capacity()) {return Err(FAULT_MEMORY as u8);}
                    ctx.ret_slots[0]=super::binary::push_view(ctx,super::binary::CowBinary::from_shared(&bytes)).ok_or(FAULT_MEMORY as u8)?;
                }
                scalar_or_pattern => {
                    let mut slots = Vec::new();
                    let encoded = encode_entry_value(ctx,shape,&scalar_or_pattern,&mut slots);
                    if ctx.fault==FAULT_MEMORY || ctx.heap_bytes>ctx.max_memory_bytes {return Err(FAULT_MEMORY as u8);}
                    encoded.ok_or(invalid)?;
                    ctx.ret_slots.get_mut(..slots.len()).ok_or(invalid)?.copy_from_slice(&slots);
                }
            }
        }
        _ => { ctx.codec_error = Some("host result does not match its declaration".into()); return Err(FAULT_HOST_CALL as u8); }
    }
    if ctx.slice_fuel <= 0 {
        let control = super::jit_safepoint(ctx);
        if control != 0 { return Err(control); }
    }
    Ok(())
}


fn try_fast_uct_pattern(
    ctx: &mut JitContext<'_>,
    call: &Call,
    op_code: u8,
    uct_term_shape_id: Option<u32>,
) -> Option<Result<(), u8>> {
    match op_code {
        10 => {
            if call.arguments.len() != 1 || call.arguments[0].1 != (0..3) || ctx.ret_slots.len() < 2 {
                return None;
            }
            super::term_arena::try_encode_uct_arena(
                ctx,
                [ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]],
            )
        }
        11 => {
            if call.arguments.len() != 2
                || call.arguments[0].1 != (0..1)
                || call.arguments[1].1 != (1..2)
                || ctx.ret_slots.len() < 4
            {
                return None;
            }
            let ts_id = uct_term_shape_id?;
            super::term_arena::try_decode_uct_arena(
                ctx,
                ctx.arg_slots[0],
                Some(ctx.arg_slots[1]),
                ts_id,
            )
        }
        12 => {
            if call.arguments.len() != 1 || call.arguments[0].1 != (0..1) || ctx.ret_slots.len() < 4 {
                return None;
            }
            let ts_id = uct_term_shape_id?;
            super::term_arena::try_decode_uct_arena(ctx, ctx.arg_slots[0], None, ts_id)
        }
        13 => {
            if call.arguments.len() != 2
                || call.arguments[0].1 != (0..3)
                || call.arguments[1].1 != (3..6)
                || ctx.ret_slots.is_empty()
            {
                return None;
            }
            super::term_arena::try_term_eq_arena(
                ctx,
                [ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]],
                [ctx.arg_slots[3], ctx.arg_slots[4], ctx.arg_slots[5]],
            )
        }
        14 | 15 => {
            if call.arguments.len() != 1 || call.arguments[0].1 != (0..3) || ctx.ret_slots.len() < 2 {
                return None;
            }
            super::term_arena::try_iolist_arena(
                ctx,
                [ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]],
                op_code == 15,
            )
        }
        _ => None,
    }
}

#[inline]
fn finish_result_u64(ctx: &mut JitContext, res: Result<u64, String>) -> u8 {
    match res {
        Ok(v) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = v;
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.texts.push(msg);
        }
    }
    ctx.slice_fuel -= 2;
    if ctx.slice_fuel <= 0 {
        return super::jit_safepoint(ctx);
    }
    0
}


#[inline]
fn finish_result_opt_u64(ctx: &mut JitContext, res: Result<Option<u64>, String>) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = 0;
        }
        Ok(Some(v)) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 1;
            ctx.ret_slots[2] = v;
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.ret_slots[2] = 0;
            ctx.texts.push(msg);
        }
    }
    ctx.slice_fuel -= 2;
    if ctx.slice_fuel <= 0 {
        return super::jit_safepoint(ctx);
    }
    0
}

#[inline]
fn finish_result_opt_small_bytes(
    ctx: &mut JitContext,
    res: Result<Option<cel_table::SmallBytes>, String>,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::MAX;
        }
        Ok(Some(bytes)) => {
            let len = bytes.len();
            if len > super::binary::INLINE_BIN_CAP && !super::map::check_mem(ctx, len) {
                return FAULT_MEMORY as u8;
            }
            let Some(handle) = super::binary::push_small_bytes(ctx, bytes) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.texts.push(msg);
        }
    }
    ctx.slice_fuel -= 2;
    if ctx.slice_fuel <= 0 {
        return super::jit_safepoint(ctx);
    }
    0
}

#[inline]
fn finish_result_opt_pair(
    ctx: &mut JitContext,
    res: Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String>,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
        }
        Ok(Some((key, val))) => {
            let ks = key;
            let vs = val;
            if ks.len() <= super::binary::INLINE_BIN_CAP
                && vs.len() <= super::binary::INLINE_BIN_CAP
            {
                let need = 2 * size_of::<super::vec::VecHeader<u8>>();
                if !super::map::check_mem(ctx, need) {
                    return FAULT_MEMORY as u8;
                }
                if ctx.binaries.len() + 2 > ctx.binaries.capacity()
                    || ctx.binary_headers.len() + 2 > ctx.binary_headers.capacity()
                    || ctx.binary_caps.len() + 2 > ctx.binary_caps.capacity()
                {
                    super::binary::reserve_additional(ctx, 64);
                }
                let kh = super::binary::push_slice_prechecked(ctx, ks.as_slice());
                let vh = super::binary::push_slice_prechecked(ctx, vs.as_slice());
                if ctx.ret_slots.len() >= 4 {
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 1;
                    ctx.ret_slots[2] = kh;
                    ctx.ret_slots[3] = vh;
                }
                ctx.slice_fuel -= 2;
                if ctx.slice_fuel <= 0 {
                    return super::jit_safepoint(ctx);
                }
                return 0;
            }
            let extra = (if ks.len() > super::binary::INLINE_BIN_CAP { ks.len() } else { 0 })
                + (if vs.len() > super::binary::INLINE_BIN_CAP { vs.len() } else { 0 });
            if extra > 0 && !super::map::check_mem(ctx, extra) {
                return FAULT_MEMORY as u8;
            }
            let Some(kh) = super::binary::push_small_bytes(ctx, ks) else {
                return FAULT_MEMORY as u8;
            };
            let Some(vh) = super::binary::push_small_bytes(ctx, vs) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 1;
            ctx.ret_slots[2] = kh;
            ctx.ret_slots[3] = vh;
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
            ctx.texts.push(msg);
        }
    }
    ctx.slice_fuel -= 2;
    if ctx.slice_fuel <= 0 {
        return super::jit_safepoint(ctx);
    }
    0
}

fn push_pair_vec<K: AsRef<[u8]>>(
    ctx: &mut JitContext,
    pairs: Vec<(K, cel_table::SmallBytes)>,
) -> Option<u64> {
    let count = pairs.len();
    let mut data = super::vec::try_alloc_words(ctx, count.checked_mul(2)?)?;
    let mut total_bytes = count.checked_mul(2)?.checked_mul(size_of::<super::vec::VecHeader<u8>>())?;
    for (k, v) in &pairs {
        let kl = k.as_ref().len();
        let vl = v.len();
        if kl > super::binary::INLINE_BIN_CAP { total_bytes = total_bytes.saturating_add(kl); }
        if vl > super::binary::INLINE_BIN_CAP { total_bytes = total_bytes.saturating_add(vl); }
    }
    if total_bytes > 0 && !super::map::check_mem(ctx, total_bytes) {
        return None;
    }
    super::binary::reserve_additional(ctx, count * 2);
    for (k, v) in pairs {
        let kh = super::binary::push_slice_prechecked(ctx, k.as_ref());
        let vh = super::binary::push_slice_prechecked(ctx, v.as_slice());
        data.push(kh);
        data.push(vh);
    }
    let max_len = celc_mir::sum_layout::max_container_items().max(count);
    Some(super::vec::push_vec(
        ctx,
        super::vec::JitVec {
            elem_slots: 2,
            elem_shape_id: super::BINARY_PAIR_PLAN_ID,
            max_len,
            capacity: count,
            data: super::vec::VecStorage::Owned(data),
        },
    ))
}

#[inline]
fn get_or_cache_table_slot<'a>(
    cached: &'a mut Option<crate::concurrent::TableSlot>,
    reg: &crate::concurrent::Registry,
    id: u64,
) -> Option<&'a crate::concurrent::TableSlot> {
    let hit = cached
        .as_ref()
        .is_some_and(|slot| slot.id == id && !slot.is_closed());
    if !hit {
        *cached = reg.clone_table_slot(id);
    }
    cached.as_ref()
}

#[inline]
fn try_fast_table_point(ctx: &mut JitContext, call: &Call, fast: FastTableOp) -> Option<u8> {
    let host = ctx.table_point_host?;
    match fast {
        FastTableOp::MonotonicNs => {
            ctx.ret_slots[0] = host.monotonic_raw("monotonic_ns")?;
            ctx.slice_fuel -= 1;
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::MonotonicUs => {
            ctx.ret_slots[0] = host.monotonic_raw("monotonic_us")?;
            ctx.slice_fuel -= 1;
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::MonotonicMs => {
            ctx.ret_slots[0] = host.monotonic_raw("monotonic_ms")?;
            ctx.slice_fuel -= 1;
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::PdictGet => {
            if let Some(cell) = ctx.pdict_cell {
                let Ok(dict_ref) = cell.try_borrow() else { return Some(FAULT_HOST_CALL as u8); };
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[0] as usize)?;
                if key.len() == 8 {
                    let k_ne = unsafe { (key.as_ptr() as *const u64).read_unaligned() };
                    if let Some(v_ne) = dict_ref.as_deref().and_then(|d| d.get_u64_ne(k_ne)) {
                        drop(dict_ref);
                        let Some(h) = super::binary::push_inline_8(ctx, v_ne.to_ne_bytes()) else {
                            return Some(FAULT_MEMORY as u8);
                        };
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = h;
                        ctx.slice_fuel -= 2;
                        return Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 });
                    }
                }
                let found_handle = match dict_ref.as_deref().and_then(|d| d.get_general_ref(key)) {
                    None => {
                        drop(dict_ref);
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = u64::MAX;
                        ctx.slice_fuel -= 2;
                        return Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 });
                    }
                    Some(bytes) => {
                        let slice = bytes.as_slice();
                        if slice.len() > super::binary::INLINE_BIN_CAP && !super::map::check_mem(ctx, slice.len()) {
                            return Some(FAULT_MEMORY as u8);
                        }
                        let Some(h) = super::binary::push_slice(ctx, slice) else {
                            return Some(FAULT_MEMORY as u8);
                        };
                        h
                    }
                };
                drop(dict_ref);
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = found_handle;
                ctx.slice_fuel -= 2;
                return Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 });
            }
            let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[0] as usize)?;
            let res = host.pdict_get_raw(key)?;
            Some(finish_result_opt_small_bytes(ctx, res))
        }
        FastTableOp::PdictPut => {
            let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[0] as usize)?;
            let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
            let res = if let Some(cell) = ctx.pdict_cell {
                let Ok(mut guard) = cell.try_borrow_mut() else { return Some(FAULT_HOST_CALL as u8); };
                let r = crate::process_dict::put_raw(&mut guard, key, val);
                ctx.set_pdict_fast(guard.as_deref_mut());
                r
            } else {
                host.pdict_put_raw(key, val)?
            };
            Some(finish_result_opt_small_bytes(ctx, res))
        }
        FastTableOp::PdictErase => {
            let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[0] as usize)?;
            let res = if let Some(cell) = ctx.pdict_cell {
                let Ok(mut guard) = cell.try_borrow_mut() else { return Some(FAULT_HOST_CALL as u8); };
                let r = crate::process_dict::erase_raw(&mut guard, key);
                ctx.set_pdict_fast(guard.as_deref_mut());
                r
            } else {
                host.pdict_erase_raw(key)?
            };
            Some(finish_result_opt_small_bytes(ctx, res))
        }
        FastTableOp::PdictEntries => {
            if let Some(cell) = ctx.pdict_cell {
                let Ok(dict_ref) = cell.try_borrow() else { return Some(FAULT_HOST_CALL as u8); };
                let count = dict_ref.as_deref().map_or(0, |d| d.len());
                let Some(mut data) = super::vec::try_alloc_words(ctx, count.checked_mul(2)?) else {
                    return Some(FAULT_MEMORY as u8);
                };
                let hdr_bytes = count.saturating_mul(2).saturating_mul(size_of::<super::vec::VecHeader<u8>>());
                if hdr_bytes > 0 && !super::map::check_mem(ctx, hdr_bytes) {
                    return Some(FAULT_MEMORY as u8);
                }
                super::binary::reserve_additional(ctx, count * 2);
                if let Some(d) = dict_ref.as_deref() {
                    super::binary::push_u64_pairs_prechecked(ctx, d.u64_iter(), d.u64_len(), &mut data);
                    if d.has_general_entries() {
                        if !d.has_heap_spills() {
                            for (k, v) in d.general_iter() {
                                let kh = super::binary::push_small_bytes_ref_prechecked(ctx, k);
                                let vh = super::binary::push_small_bytes_ref_prechecked(ctx, v);
                                data.push(kh);
                                data.push(vh);
                            }
                        } else {
                            for (k, v) in d.general_iter() {
                                let ks = k.as_slice();
                                let vs = v.as_slice();
                                if (ks.len() > super::binary::INLINE_BIN_CAP || vs.len() > super::binary::INLINE_BIN_CAP)
                                    && !super::map::check_mem(
                                        ctx,
                                        (if ks.len() > super::binary::INLINE_BIN_CAP { ks.len() } else { 0 })
                                            + (if vs.len() > super::binary::INLINE_BIN_CAP { vs.len() } else { 0 }),
                                    )
                                {
                                    return Some(FAULT_MEMORY as u8);
                                }
                                let kh = super::binary::push_small_bytes_ref_prechecked(ctx, k);
                                let vh = super::binary::push_small_bytes_ref_prechecked(ctx, v);
                                data.push(kh);
                                data.push(vh);
                            }
                        }
                    }
                }
                drop(dict_ref);
                let max_len = celc_mir::sum_layout::max_container_items().max(count);
                let vh = super::vec::push_vec(
                    ctx,
                    super::vec::JitVec {
                        elem_slots: 2,
                        elem_shape_id: super::BINARY_PAIR_PLAN_ID,
                        max_len,
                        capacity: count,
                        data: super::vec::VecStorage::Owned(data),
                    },
                );
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = vh;
                ctx.slice_fuel -= 2 + count as i64;
                return Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 });
            }
            let res = host.pdict_entries_raw()?;
            match res {
                Ok(pairs) => {
                    let count = pairs.len() as i64;
                    let Some(vh) = push_pair_vec(ctx, pairs) else {
                        return Some(FAULT_MEMORY as u8);
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = vh;
                    ctx.slice_fuel -= 2 + count;
                }
                Err(msg) => {
                    if !super::map::check_mem(ctx, msg.capacity()) {
                        return Some(FAULT_MEMORY as u8);
                    }
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = ctx.texts.len() as u64;
                    ctx.texts.push(msg);
                    ctx.slice_fuel -= 2;
                }
            }
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::PdictSize => {
            let res = if let Some(cell) = ctx.pdict_cell {
                let Ok(guard) = cell.try_borrow() else { return Some(FAULT_HOST_CALL as u8); };
                Ok(crate::process_dict::size_raw(&guard))
            } else {
                host.pdict_size_raw()?
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::TableGet { ordered } => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                    crate::concurrent::Registry::table_get_on_slot(slot, owner, ordered, key)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                host.table_get_raw(ordered, id, key)?
            };
            Some(finish_result_opt_small_bytes(ctx, res))
        }
        FastTableOp::TablePut { ordered, if_absent } => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                    let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                    crate::concurrent::Registry::table_put_on_slot(slot, owner, ordered, key, val, if_absent)
                        .map(u64::from)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                host.table_put_raw(ordered, id, key, val, if_absent)?.map(u64::from)
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::TableRemove { ordered } => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                    crate::concurrent::Registry::table_remove_on_slot(slot, owner, ordered, key)
                        .map(u64::from)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                host.table_remove_raw(ordered, id, key)?.map(u64::from)
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::TableLen { ordered } => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    crate::concurrent::Registry::table_len_on_slot(slot, owner, ordered)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                host.table_len_raw(ordered, id)?
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::TableWhereis { module } => {
            let (_, reg) = ctx.table_registry?;
            let name = super::text::resolve_str(ctx, ctx.arg_slots[0])?;
            let found = reg.table_whereis_raw(module, name);
            Some(finish_result_opt_u64(ctx, Ok(found)))
        }
        FastTableOp::TableScan => {
            let id = ctx.arg_slots[0];
            let cursor = ctx.arg_slots[1];
            let limit = ctx.arg_slots[2];
            if let Some((owner, reg)) = ctx.table_registry {
                let slot_opt = {
                    let hit = ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed());
                    if !hit {
                        ctx.cached_table = reg.clone_table_slot(id);
                    }
                    ctx.cached_table.clone()
                };
                if let Some(slot) = slot_opt {
                    let cap_hint = (limit.min(256) as usize).saturating_mul(2);
                    let mut data = super::arena::ArenaVec::new_in(super::arena::Arena);
                    let mut mem_fault = false;
                    let scan_res = crate::concurrent::Registry::table_scan_for_each_on_slot(
                        &slot,
                        owner,
                        cursor,
                        limit,
                        |ks, vs| -> Result<(), u8> {
                            if data.is_empty() {
                                if !super::map::check_mem(ctx, cap_hint.saturating_mul(8)) {
                                    mem_fault = true;
                                    return Err(FAULT_MEMORY as u8);
                                }
                                data.reserve(cap_hint);
                                super::binary::reserve_additional(ctx, cap_hint);
                            }
                            let need = 2 * size_of::<super::vec::VecHeader<u8>>()
                                + (if ks.len() > super::binary::INLINE_BIN_CAP { ks.len() } else { 0 })
                                + (if vs.len() > super::binary::INLINE_BIN_CAP { vs.len() } else { 0 });
                            if !super::map::check_mem(ctx, need) {
                                mem_fault = true;
                                return Err(FAULT_MEMORY as u8);
                            }
                            if ctx.binaries.len() + 2 > ctx.binaries.capacity()
                                || ctx.binary_headers.len() + 2 > ctx.binary_headers.capacity()
                                || ctx.binary_caps.len() + 2 > ctx.binary_caps.capacity()
                            {
                                super::binary::reserve_additional(ctx, 64);
                            }
                            let kh = super::binary::push_small_bytes_ref_prechecked(ctx, ks);
                            let vh = super::binary::push_small_bytes_ref_prechecked(ctx, vs);
                            data.push(kh);
                            data.push(vh);
                            Ok(())
                        },
                    );
                    drop(slot);
                    if mem_fault {
                        return Some(FAULT_MEMORY as u8);
                    }
                    match scan_res {
                        Ok(Ok((next, count))) => {
                            let max_len = celc_mir::sum_layout::max_container_items().max(count);
                            let vh = super::vec::push_vec(
                                ctx,
                                super::vec::JitVec {
                                    elem_slots: 2,
                                    elem_shape_id: super::BINARY_PAIR_PLAN_ID,
                                    max_len,
                                    capacity: count,
                                    data: super::vec::VecStorage::Owned(data),
                                },
                            );
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = next;
                            ctx.ret_slots[2] = vh;
                            ctx.slice_fuel -= 2 + count as i64;
                        }
                        Ok(Err(msg)) => {
                            if !super::map::check_mem(ctx, msg.capacity()) {
                                return Some(FAULT_MEMORY as u8);
                            }
                            ctx.ret_slots[0] = 1;
                            ctx.ret_slots[1] = ctx.texts.len() as u64;
                            ctx.ret_slots[2] = 0;
                            ctx.texts.push(msg);
                            ctx.slice_fuel -= 2;
                        }
                        Err(fault) => return Some(fault),
                    }
                    return Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 });
                }
            }
            let res = host.table_scan_raw(id, cursor, limit)?;
            match res {
                Ok((next, pairs)) => {
                    let count = pairs.len() as i64;
                    let Some(vh) = push_pair_vec(ctx, pairs) else {
                        return Some(FAULT_MEMORY as u8);
                    };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = next;
                    ctx.ret_slots[2] = vh;
                    ctx.slice_fuel -= 2 + count;
                }
                Err(msg) => {
                    if !super::map::check_mem(ctx, msg.capacity()) {
                        return Some(FAULT_MEMORY as u8);
                    }
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = ctx.texts.len() as u64;
                    ctx.ret_slots[2] = 0;
                    ctx.texts.push(msg);
                    ctx.slice_fuel -= 2;
                }
            }
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::OrderedFirst => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    crate::concurrent::Registry::ordered_first_on_slot(slot, owner)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                host.ordered_table_first_raw(id)?
            };
            Some(finish_result_opt_pair(ctx, res))
        }
        FastTableOp::OrderedNext => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                    crate::concurrent::Registry::ordered_next_on_slot(slot, owner, key)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                host.ordered_table_next_raw(id, key)?
            };
            Some(finish_result_opt_pair(ctx, res))
        }
        FastTableOp::OrderedLast => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    crate::concurrent::Registry::ordered_last_on_slot(slot, owner)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                host.ordered_table_last_raw(id)?
            };
            Some(finish_result_opt_pair(ctx, res))
        }
        FastTableOp::OrderedPrev => {
            let id = ctx.arg_slots[0];
            let res = if let Some((owner, reg)) = ctx.table_registry {
                if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                    let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                    crate::concurrent::Registry::ordered_prev_on_slot(slot, owner, key)
                } else {
                    Err("closed, foreign or incorrect shared resource handle".into())
                }
            } else {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                host.ordered_table_prev_raw(id, key)?
            };
            Some(finish_result_opt_pair(ctx, res))
        }
        FastTableOp::OrderedRange => {
            let id = ctx.arg_slots[0];
            let limit = ctx.arg_slots[3];
            if let Some((owner, reg)) = ctx.table_registry {
                let slot_opt = {
                    let hit = ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed());
                    if !hit {
                        ctx.cached_table = reg.clone_table_slot(id);
                    }
                    ctx.cached_table.clone()
                };
                if let Some(slot) = slot_opt {
                    // Copy short start/end bounds onto the stack so ctx.binary_headers can grow freely while streaming.
                    let (start_buf, end_buf) = {
                        let st = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                        let en = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                        (cel_table::SmallBytes::from_slice(st), cel_table::SmallBytes::from_slice(en))
                    };
                    let cap_hint = (limit.min(256) as usize).saturating_mul(2);
                    let mut data = super::arena::ArenaVec::new_in(super::arena::Arena);
                    let mut mem_fault = false;
                    let range_res = crate::concurrent::Registry::ordered_range_for_each_on_slot(
                        &slot,
                        owner,
                        start_buf.as_slice(),
                        end_buf.as_slice(),
                        limit,
                        |ks, vs| -> Result<(), u8> {
                            if data.is_empty() {
                                if !super::map::check_mem(ctx, cap_hint.saturating_mul(8)) {
                                    mem_fault = true;
                                    return Err(FAULT_MEMORY as u8);
                                }
                                data.reserve(cap_hint);
                                super::binary::reserve_additional(ctx, cap_hint);
                            }
                            let need = 2 * size_of::<super::vec::VecHeader<u8>>()
                                + (if ks.len() > super::binary::INLINE_BIN_CAP { ks.len() } else { 0 })
                                + (if vs.len() > super::binary::INLINE_BIN_CAP { vs.len() } else { 0 });
                            if !super::map::check_mem(ctx, need) {
                                mem_fault = true;
                                return Err(FAULT_MEMORY as u8);
                            }
                            if ctx.binaries.len() + 2 > ctx.binaries.capacity()
                                || ctx.binary_headers.len() + 2 > ctx.binary_headers.capacity()
                                || ctx.binary_caps.len() + 2 > ctx.binary_caps.capacity()
                            {
                                super::binary::reserve_additional(ctx, 64);
                            }
                            let kh = super::binary::push_small_bytes_ref_prechecked(ctx, ks);
                            let vh = super::binary::push_small_bytes_ref_prechecked(ctx, vs);
                            data.push(kh);
                            data.push(vh);
                            Ok(())
                        },
                    );
                    if mem_fault {
                        return Some(FAULT_MEMORY as u8);
                    }
                    match range_res {
                        Ok(count) => {
                            let max_len = celc_mir::sum_layout::max_container_items().max(count);
                            let vh = super::vec::push_vec(
                                ctx,
                                super::vec::JitVec {
                                    elem_slots: 2,
                                    elem_shape_id: super::BINARY_PAIR_PLAN_ID,
                                    max_len,
                                    capacity: count,
                                    data: super::vec::VecStorage::Owned(data),
                                },
                            );
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = vh;
                            ctx.slice_fuel -= 2 + count as i64;
                        }
                        Err(Ok(msg)) => {
                            if !super::map::check_mem(ctx, msg.capacity()) {
                                return Some(FAULT_MEMORY as u8);
                            }
                            ctx.ret_slots[0] = 1;
                            ctx.ret_slots[1] = ctx.texts.len() as u64;
                            ctx.texts.push(msg);
                            ctx.slice_fuel -= 2;
                        }
                        Err(Err(code)) => return Some(code),
                    }
                } else {
                    let msg: String = "closed, foreign or incorrect shared resource handle".into();
                    if !super::map::check_mem(ctx, msg.capacity()) {
                        return Some(FAULT_MEMORY as u8);
                    }
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = ctx.texts.len() as u64;
                    ctx.texts.push(msg);
                    ctx.slice_fuel -= 2;
                }
            } else {
                let start = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let end = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                let res = host.ordered_table_range_raw(id, start, end, limit)?;
                match res {
                    Ok(pairs) => {
                        let count = pairs.len() as i64;
                        let Some(vh) = push_pair_vec(ctx, pairs) else {
                            return Some(FAULT_MEMORY as u8);
                        };
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = vh;
                        ctx.slice_fuel -= 2 + count;
                    }
                    Err(msg) => {
                        if !super::map::check_mem(ctx, msg.capacity()) {
                            return Some(FAULT_MEMORY as u8);
                        }
                        ctx.ret_slots[0] = 1;
                        ctx.ret_slots[1] = ctx.texts.len() as u64;
                        ctx.texts.push(msg);
                        ctx.slice_fuel -= 2;
                    }
                }
            }
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::OrderedPrefix => {
            let id = ctx.arg_slots[0];
            let limit = ctx.arg_slots[2];
            if let Some((owner, reg)) = ctx.table_registry {
                let slot_opt = {
                    let hit = ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed());
                    if !hit {
                        ctx.cached_table = reg.clone_table_slot(id);
                    }
                    ctx.cached_table.clone()
                };
                if let Some(slot) = slot_opt {
                    let prefix_buf = {
                        let pre = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                        cel_table::SmallBytes::from_slice(pre)
                    };
                    let cap_hint = (limit.min(256) as usize).saturating_mul(2);
                    let mut data = super::arena::ArenaVec::new_in(super::arena::Arena);
                    let mut mem_fault = false;
                    let prefix_res = crate::concurrent::Registry::ordered_prefix_for_each_on_slot(
                        &slot,
                        owner,
                        prefix_buf.as_slice(),
                        limit,
                        |ks, vs| -> Result<(), u8> {
                            if data.is_empty() {
                                if !super::map::check_mem(ctx, cap_hint.saturating_mul(8)) {
                                    mem_fault = true;
                                    return Err(FAULT_MEMORY as u8);
                                }
                                data.reserve(cap_hint);
                                super::binary::reserve_additional(ctx, cap_hint);
                            }
                            let need = 2 * size_of::<super::vec::VecHeader<u8>>()
                                + (if ks.len() > super::binary::INLINE_BIN_CAP { ks.len() } else { 0 })
                                + (if vs.len() > super::binary::INLINE_BIN_CAP { vs.len() } else { 0 });
                            if !super::map::check_mem(ctx, need) {
                                mem_fault = true;
                                return Err(FAULT_MEMORY as u8);
                            }
                            if ctx.binaries.len() + 2 > ctx.binaries.capacity()
                                || ctx.binary_headers.len() + 2 > ctx.binary_headers.capacity()
                                || ctx.binary_caps.len() + 2 > ctx.binary_caps.capacity()
                            {
                                super::binary::reserve_additional(ctx, 64);
                            }
                            let kh = super::binary::push_small_bytes_ref_prechecked(ctx, ks);
                            let vh = super::binary::push_small_bytes_ref_prechecked(ctx, vs);
                            data.push(kh);
                            data.push(vh);
                            Ok(())
                        },
                    );
                    if mem_fault {
                        return Some(FAULT_MEMORY as u8);
                    }
                    match prefix_res {
                        Ok(count) => {
                            let max_len = celc_mir::sum_layout::max_container_items().max(count);
                            let vh = super::vec::push_vec(
                                ctx,
                                super::vec::JitVec {
                                    elem_slots: 2,
                                    elem_shape_id: super::BINARY_PAIR_PLAN_ID,
                                    max_len,
                                    capacity: count,
                                    data: super::vec::VecStorage::Owned(data),
                                },
                            );
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = vh;
                            ctx.slice_fuel -= 2 + count as i64;
                        }
                        Err(Ok(msg)) => {
                            if !super::map::check_mem(ctx, msg.capacity()) {
                                return Some(FAULT_MEMORY as u8);
                            }
                            ctx.ret_slots[0] = 1;
                            ctx.ret_slots[1] = ctx.texts.len() as u64;
                            ctx.texts.push(msg);
                            ctx.slice_fuel -= 2;
                        }
                        Err(Err(code)) => return Some(code),
                    }
                } else {
                    let msg: String = "closed, foreign or incorrect shared resource handle".into();
                    if !super::map::check_mem(ctx, msg.capacity()) {
                        return Some(FAULT_MEMORY as u8);
                    }
                    ctx.ret_slots[0] = 1;
                    ctx.ret_slots[1] = ctx.texts.len() as u64;
                    ctx.texts.push(msg);
                    ctx.slice_fuel -= 2;
                }
                Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
            } else {
                None
            }
        }
        FastTableOp::PtermGet => {
            let reg = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?;
            let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[0] as usize)?;
            Some(finish_result_opt_small_bytes(ctx, Ok(reg.pterm_get(key))))
        }
        FastTableOp::PtermPut => {
            let reg = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?;
            let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[0] as usize)?;
            let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
            Some(finish_result_u64(ctx, reg.pterm_put(key, val).map(u64::from)))
        }
        FastTableOp::PtermErase => {
            let reg = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?;
            let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[0] as usize)?;
            Some(finish_result_u64(ctx, Ok(u64::from(reg.pterm_erase(key)))))
        }
        FastTableOp::PtermEntries => {
            let reg = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?;
            let pairs = reg.pterm_entries();
            let count = pairs.len() as i64;
            let Some(vh) = push_pair_vec(ctx, pairs) else {
                return Some(FAULT_MEMORY as u8);
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = vh;
            ctx.slice_fuel -= 2 + count;
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::PtermInfo => {
            let reg = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?;
            let (count, bytes) = reg.pterm_info();
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = count;
            ctx.ret_slots[2] = bytes;
            ctx.slice_fuel -= 1;
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::AtomicLoadU64 => {
            let res = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?.atomic_u64(crate::concurrent::AtomicU64Op::Load, ctx.arg_slots[0], 0);
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::AtomicStoreU64 => {
            let res = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?.atomic_u64(crate::concurrent::AtomicU64Op::Store, ctx.arg_slots[0], ctx.arg_slots[1]);
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::AtomicFetchAddU64 => {
            let res = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?.atomic_u64(crate::concurrent::AtomicU64Op::FetchAdd, ctx.arg_slots[0], ctx.arg_slots[1]);
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::AtomicArrayLoadU64 => {
            let res = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?.atomic_array_u64(crate::concurrent::AtomicU64Op::Load, ctx.arg_slots[0], ctx.arg_slots[1], 0);
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::AtomicArrayStoreU64 => {
            let res = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?.atomic_array_u64(crate::concurrent::AtomicU64Op::Store, ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]);
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::AtomicArrayFetchAddU64 => {
            let res = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?.atomic_array_u64(crate::concurrent::AtomicU64Op::FetchAdd, ctx.arg_slots[0], ctx.arg_slots[1], ctx.arg_slots[2]);
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::AtomicArrayLen => {
            let res = ctx.table_registry.map(|(_, r)| r).or_else(|| host.atomic_registry())?.atomic_array_len(ctx.arg_slots[0]);
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::EtsInsertU64_4 => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let c0 = ctx.arg_slots[1];
            let c1 = ctx.arg_slots[2];
            let c2 = ctx.arg_slots[3];
            let c3 = ctx.arg_slots[4];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::ets_insert_u64_4_on_slot(slot, owner, c0, c1, c2, c3)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::EtsLen => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::ets_len_on_slot(slot, owner)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::EtsLookupElementU64 => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let key = ctx.arg_slots[1];
            let col = ctx.arg_slots[2];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::ets_lookup_element_u64_on_slot(slot, owner, key, col)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_opt_u64(ctx, res))
        }
        FastTableOp::EtsUpdateCounterU64 => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let key = ctx.arg_slots[1];
            let col = ctx.arg_slots[2];
            let delta = ctx.arg_slots[3] as i64;
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::ets_update_counter_u64_on_slot(slot, owner, key, col, delta)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::EtsUpdateElementU64 => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let key = ctx.arg_slots[1];
            let col = ctx.arg_slots[2];
            let val = ctx.arg_slots[3];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::ets_update_element_u64_on_slot(slot, owner, key, col, val)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::EtsMemberU64 => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let key = ctx.arg_slots[1];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::ets_member_u64_on_slot(slot, owner, key)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::EtsDeleteU64 => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let key = ctx.arg_slots[1];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::ets_delete_u64_on_slot(slot, owner, key)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::EtsInsert { if_absent } => {
            try_fast_ets_insert_or_del_obj(ctx, call, if_absent, false)
        }
        FastTableOp::EtsDeleteObject => {
            try_fast_ets_insert_or_del_obj(ctx, call, false, true)
        }
        FastTableOp::EtsLookup { term_shape_id } => {
            try_fast_ets_lookup(ctx, call, term_shape_id)
        }
        FastTableOp::EtsLookupElement { term_shape_id } => {
            try_fast_ets_lookup_element(ctx, call, term_shape_id)
        }
        FastTableOp::EtsUpdateElement => {
            try_fast_ets_update_element(ctx, call)
        }
        FastTableOp::EtsMember => {
            try_fast_ets_key_bool(ctx, call, false)
        }
        FastTableOp::EtsDelete => {
            try_fast_ets_key_bool(ctx, call, true)
        }
        FastTableOp::EtsTab2List { term_shape_id } => {
            use cel_table::ets::{ColSlot, ScalarKind, VarKind};
            let ts_id = term_shape_id?;
            let ValueShape::Result(ok_shape, _) = call.result.as_ref()? else {
                return None;
            };
            let ValueShape::Vector(term_shape) = ok_shape.as_ref() else {
                return None;
            };
            let ValueShape::Enum { variants, .. } = term_shape.as_ref() else {
                return None;
            };
            let (_, Some(ValueShape::Vector(heap_term_shape))) = variants.get(9)? else {
                return None;
            };
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let slot = get_or_cache_table_slot(&mut ctx.cached_table, reg, id)?;
            let crate::concurrent::Resource::Table(entry) = slot.value() else {
                return None;
            };
            let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
            if !entry.check_access_fast(owner, creator, false) {
                return None;
            }
            let (schema, rows) = entry.ets_tab2list()?;
            if schema
                .cols
                .iter()
                .any(|c| matches!(c.slot, ColSlot::Var { kind: VarKind::Term, .. }))
            {
                return None;
            }
            let schema_cols = schema.cols.clone();
            let nrows = rows.len();
            let ncols = schema_cols.len();
            let total_cells = nrows.checked_mul(ncols)?;
            let base_bytes = nrows
                .saturating_mul(ncols.saturating_mul(32).saturating_add(48))
                .saturating_add(32);
            if !super::map::check_mem(ctx, base_bytes) {
                return Some(FAULT_MEMORY as u8);
            }
            let heap_elem_shape_id = super::register_runtime_clone_plan(ctx, heap_term_shape);
            let term_elem_shape_id = super::register_runtime_clone_plan(ctx, term_shape);
            let _ = ctx.term_nodes.try_reserve(total_cells.saturating_mul(4)); ctx.sync_term_nodes_view();
            ctx.vecs.reserve(nrows + 1);
            ctx.vec_headers.reserve(nrows + 1);
            let Some(mut outer) = super::vec::try_alloc_words(ctx, nrows.checked_mul(3)?) else {
                return Some(FAULT_MEMORY as u8);
            };
            let max_len = celc_mir::sum_layout::max_container_items()
                .max(nrows)
                .max(ncols);
            for row in &rows {
                let Some(mut tuple_handles) = super::vec::try_alloc_words(ctx, ncols) else {
                    return Some(FAULT_MEMORY as u8);
                };
                for desc in &schema_cols {
                    let words = match desc.slot {
                        ColSlot::Fixed { slot: fslot, kind } => {
                            let w = row.fixed_at(fslot as usize);
                            match kind {
                                ScalarKind::U64 => [3, w, 0],
                                ScalarKind::I64 => [2, w, 0],
                                ScalarKind::F64 => [4, w, 0],
                                ScalarKind::Bool => [1, u64::from(w != 0), 0],
                                ScalarKind::Atom => [5, w, 0],
                                ScalarKind::Char => [20, w, 0],
                            }
                        }
                        ColSlot::Var { slot: vslot, kind } => {
                            let sb = row.var_at(vslot as usize);
                            match kind {
                                VarKind::String => {
                                    let Ok(s) = std::str::from_utf8(sb.as_slice()) else {
                                        return None;
                                    };
                                    if s.len() > 23 && !super::map::check_mem(ctx, s.len()) {
                                        return Some(FAULT_MEMORY as u8);
                                    }
                                    let th = ctx.texts.push_str_slice(s);
                                    [6, th, 0]
                                }
                                VarKind::Binary | VarKind::Encoded => {
                                    let slice = sb.as_slice();
                                    let extra = (if slice.len() > super::binary::INLINE_BIN_CAP { slice.len() } else { 0 })
                                        + size_of::<super::vec::VecHeader<u8>>();
                                    if !super::map::check_mem(ctx, extra) {
                                        return Some(FAULT_MEMORY as u8);
                                    }
                                    let Some(bh) = super::binary::push_small_bytes(ctx, sb.clone()) else {
                                        return Some(FAULT_MEMORY as u8);
                                    };
                                    [7, bh, 0]
                                }
                                VarKind::Term => unreachable!(),
                            }
                        }
                    };
                    let Some(cell_h) = super::term_arena::push_term_node(ctx, ts_id, words) else {
                        return Some(FAULT_MEMORY as u8);
                    };
                    tuple_handles.push(cell_h);
                }
                let row_vec_h = super::vec::push_vec(
                    ctx,
                    super::vec::JitVec {
                        elem_slots: 1,
                        elem_shape_id: heap_elem_shape_id,
                        max_len,
                        capacity: ncols,
                        data: super::vec::VecStorage::Owned(tuple_handles),
                    },
                );
                outer.push(9);
                outer.push(row_vec_h);
                outer.push(0);
            }
            let outer_vec_h = super::vec::push_vec(
                ctx,
                super::vec::JitVec {
                    elem_slots: 3,
                    elem_shape_id: term_elem_shape_id,
                    max_len,
                    capacity: nrows,
                    data: super::vec::VecStorage::Owned(outer),
                },
            );
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = outer_vec_h;
            ctx.slice_fuel -= 2 + (nrows as i64);
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::EtsSelectFilterPage { term_shape_id } => {
            use cel_table::ets::{ColSlot, ScalarKind, VarKind};
            let ts_id = term_shape_id?;
            let ValueShape::Result(ok_shape, _) = call.result.as_ref()? else {
                return None;
            };
            let ValueShape::Struct { fields, .. } = ok_shape.as_ref() else {
                return None;
            };
            let ValueShape::Vector(term_shape) = &fields.first()?.1 else {
                return None;
            };
            let ValueShape::Enum { variants, .. } = term_shape.as_ref() else {
                return None;
            };
            let (_, Some(ValueShape::Vector(heap_term_shape))) = variants.get(9)? else {
                return None;
            };
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let filter_spec = super::text::resolve_str(ctx, ctx.arg_slots[1])?.to_owned();
            let limit = usize::try_from(ctx.arg_slots[2]).unwrap_or(usize::MAX);
            let cursor = ctx.arg_slots[3];
            let slot = get_or_cache_table_slot(&mut ctx.cached_table, reg, id)?;
            let crate::concurrent::Resource::Table(entry) = slot.value() else {
                return None;
            };
            let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
            if !entry.check_access_fast(owner, creator, false) {
                return None;
            }
            let page_res = entry.ets_select_page(&filter_spec, limit, cursor)?;
            let (schema, page) = match page_res {
                Ok(pair) => pair,
                Err(_) => return None,
            };
            if schema
                .cols
                .iter()
                .any(|c| matches!(c.slot, ColSlot::Var { kind: VarKind::Term, .. }))
            {
                return None;
            }
            let schema_cols = schema.cols.clone();
            let rows = page.rows;
            let nrows = rows.len();
            let ncols = schema_cols.len();
            let total_cells = nrows.checked_mul(ncols)?;
            let base_bytes = nrows
                .saturating_mul(ncols.saturating_mul(32).saturating_add(48))
                .saturating_add(32);
            if !super::map::check_mem(ctx, base_bytes) {
                return Some(FAULT_MEMORY as u8);
            }
            let heap_elem_shape_id = super::register_runtime_clone_plan(ctx, heap_term_shape);
            let term_elem_shape_id = super::register_runtime_clone_plan(ctx, term_shape);
            let _ = ctx.term_nodes.try_reserve(total_cells.saturating_mul(4)); ctx.sync_term_nodes_view();
            ctx.vecs.reserve(nrows + 1);
            ctx.vec_headers.reserve(nrows + 1);
            let Some(mut outer) = super::vec::try_alloc_words(ctx, nrows.checked_mul(3)?) else {
                return Some(FAULT_MEMORY as u8);
            };
            let max_len = celc_mir::sum_layout::max_container_items()
                .max(nrows)
                .max(ncols);
            for row in &rows {
                let Some(mut tuple_handles) = super::vec::try_alloc_words(ctx, ncols) else {
                    return Some(FAULT_MEMORY as u8);
                };
                for desc in &schema_cols {
                    let words = match desc.slot {
                        ColSlot::Fixed { slot: fslot, kind } => {
                            let w = row.fixed_at(fslot as usize);
                            match kind {
                                ScalarKind::U64 => [3, w, 0],
                                ScalarKind::I64 => [2, w, 0],
                                ScalarKind::F64 => [4, w, 0],
                                ScalarKind::Bool => [1, u64::from(w != 0), 0],
                                ScalarKind::Atom => [5, w, 0],
                                ScalarKind::Char => [20, w, 0],
                            }
                        }
                        ColSlot::Var { slot: vslot, kind } => {
                            let sb = row.var_at(vslot as usize);
                            match kind {
                                VarKind::String => {
                                    let Ok(s) = std::str::from_utf8(sb.as_slice()) else {
                                        return None;
                                    };
                                    if s.len() > 23 && !super::map::check_mem(ctx, s.len()) {
                                        return Some(FAULT_MEMORY as u8);
                                    }
                                    let th = ctx.texts.push_str_slice(s);
                                    [6, th, 0]
                                }
                                VarKind::Binary | VarKind::Encoded => {
                                    let slice = sb.as_slice();
                                    let extra = (if slice.len() > super::binary::INLINE_BIN_CAP { slice.len() } else { 0 })
                                        + size_of::<super::vec::VecHeader<u8>>();
                                    if !super::map::check_mem(ctx, extra) {
                                        return Some(FAULT_MEMORY as u8);
                                    }
                                    let Some(bh) = super::binary::push_small_bytes(ctx, sb.clone()) else {
                                        return Some(FAULT_MEMORY as u8);
                                    };
                                    [7, bh, 0]
                                }
                                VarKind::Term => unreachable!(),
                            }
                        }
                    };
                    let Some(cell_h) = super::term_arena::push_term_node(ctx, ts_id, words) else {
                        return Some(FAULT_MEMORY as u8);
                    };
                    tuple_handles.push(cell_h);
                }
                let row_vec_h = super::vec::push_vec(
                    ctx,
                    super::vec::JitVec {
                        elem_slots: 1,
                        elem_shape_id: heap_elem_shape_id,
                        max_len,
                        capacity: ncols,
                        data: super::vec::VecStorage::Owned(tuple_handles),
                    },
                );
                outer.push(9);
                outer.push(row_vec_h);
                outer.push(0);
            }
            let outer_vec_h = super::vec::push_vec(
                ctx,
                super::vec::JitVec {
                    elem_slots: 3,
                    elem_shape_id: term_elem_shape_id,
                    max_len,
                    capacity: nrows,
                    data: super::vec::VecStorage::Owned(outer),
                },
            );
            // Result< { Vec<Term>, Option<u64> }, String > -> [0, outer_vec_h, cont_tag, cont_val]
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = outer_vec_h;
            match page.continuation {
                Some(next_c) => {
                    ctx.ret_slots[2] = 1;
                    ctx.ret_slots[3] = next_c;
                }
                None => {
                    ctx.ret_slots[2] = 0;
                    ctx.ret_slots[3] = 0;
                }
            }
            ctx.slice_fuel -= 2 + (nrows as i64);
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::CacheGet => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::cache_get_on_slot(slot, owner, key)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_opt_small_bytes(ctx, res))
        }
        FastTableOp::CachePut => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                crate::concurrent::Registry::cache_put_on_slot(slot, owner, key, val).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::CacheRemove => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::cache_remove_on_slot(slot, owner, key).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::CacheLen => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::cache_len_on_slot(slot, owner)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::BagInsert { duplicate } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                crate::concurrent::Registry::bag_insert_on_slot(slot, owner, duplicate, key, val).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::BagContains { duplicate } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                crate::concurrent::Registry::bag_contains_on_slot(slot, owner, duplicate, key, val).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::BagCount { duplicate } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::bag_count_on_slot(slot, owner, duplicate, key)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::BagDeleteKey { duplicate } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::bag_delete_key_on_slot(slot, owner, duplicate, key)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::BagDeleteObject { duplicate } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                crate::concurrent::Registry::bag_delete_object_on_slot(slot, owner, duplicate, key, val)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::BagLen { duplicate } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::bag_len_on_slot(slot, owner, duplicate)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::ZSetZadd => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let member = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let score = f64::from_bits(ctx.arg_slots[2]);
                crate::concurrent::Registry::zset_zadd_on_slot(slot, owner, member, score).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::ZSetZincrby => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let member = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let delta = f64::from_bits(ctx.arg_slots[2]);
                crate::concurrent::Registry::zset_zincrby_on_slot(slot, owner, member, delta).map(f64::to_bits)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::ZSetZscore => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let member = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::zset_zscore_on_slot(slot, owner, member).map(|o| o.map(f64::to_bits))
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_opt_u64(ctx, res))
        }
        FastTableOp::ZSetZrem => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let member = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::zset_zrem_on_slot(slot, owner, member).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::ZSetLen => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                crate::concurrent::Registry::zset_len_on_slot(slot, owner)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::CachePutEx => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let ttl_ms = ctx.arg_slots[3];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                let val = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[2] as usize)?;
                crate::concurrent::Registry::cache_put_ex_on_slot(slot, owner, key, val, ttl_ms).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::CacheTtl => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::cache_ttl_on_slot(slot, owner, key)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_opt_u64(ctx, res))
        }
        FastTableOp::CacheTouch => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let key = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::cache_touch_on_slot(slot, owner, key).map(u64::from)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_u64(ctx, res))
        }
        FastTableOp::BagLookup { duplicate } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let hit = ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed());
            if !hit {
                ctx.cached_table = reg.clone_table_slot(id);
            }
            let slot_opt = ctx.cached_table.take();
            if let Some(slot) = slot_opt {
                let mut stack_key = [0u8; 256];
                let mut heap_key = None;
                let key_len = {
                    let Some(k) = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize) else {
                        ctx.cached_table = Some(slot);
                        return None;
                    };
                    let kl = k.len();
                    if kl <= 256 {
                        stack_key[..kl].copy_from_slice(k);
                    } else {
                        heap_key = Some(cel_table::SmallBytes::from_slice(k));
                    }
                    kl
                };
                let key_slice = match &heap_key {
                    Some(sb) => sb.as_slice(),
                    None => &stack_key[..key_len],
                };
                let mut data = super::arena::ArenaVec::new_in(super::arena::Arena);
                let mut mem_fault = false;
                let res = crate::concurrent::Registry::bag_lookup_for_each_on_slot(
                    &slot,
                    owner,
                    duplicate,
                    key_slice,
                    |vs| -> Result<(), u8> {
                        if data.is_empty() {
                            if !super::map::check_mem(ctx, 4 * 8) {
                                mem_fault = true;
                                return Err(FAULT_MEMORY as u8);
                            }
                            data.reserve(4);
                        } else if data.len() == data.capacity()
                            && !super::map::check_mem(ctx, data.capacity() * 8)
                        {
                            mem_fault = true;
                            return Err(FAULT_MEMORY as u8);
                        }
                        let need = size_of::<super::vec::VecHeader<u8>>()
                            + (if vs.len() > super::binary::INLINE_BIN_CAP { vs.len() } else { 0 });
                        if !super::map::check_mem(ctx, need) {
                            mem_fault = true;
                            return Err(FAULT_MEMORY as u8);
                        }
                        if ctx.binaries.len() + 1 > ctx.binaries.capacity()
                            || ctx.binary_headers.len() + 1 > ctx.binary_headers.capacity()
                            || ctx.binary_caps.len() + 1 > ctx.binary_caps.capacity()
                        {
                            super::binary::reserve_additional(ctx, 64);
                        }
                        let vh = super::binary::push_small_bytes_ref_prechecked(ctx, vs);
                        data.push(vh);
                        Ok(())
                    },
                );
                ctx.cached_table = Some(slot);
                if mem_fault {
                    return Some(FAULT_MEMORY as u8);
                }
                match res {
                    Ok(count) => {
                        let max_len = celc_mir::sum_layout::max_container_items().max(count);
                        let vh = super::vec::push_vec(
                            ctx,
                            super::vec::JitVec {
                                elem_slots: 1,
                                elem_shape_id: super::BINARY_SINGLE_PLAN_ID,
                                max_len,
                                capacity: count,
                                data: super::vec::VecStorage::Owned(data),
                            },
                        );
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = vh;
                        ctx.slice_fuel -= 2 + count as i64;
                    }
                    Err(Ok(msg)) => {
                        if !super::map::check_mem(ctx, msg.capacity()) {
                            return Some(FAULT_MEMORY as u8);
                        }
                        ctx.ret_slots[0] = 1;
                        ctx.ret_slots[1] = ctx.texts.len() as u64;
                        ctx.texts.push(msg);
                        ctx.slice_fuel -= 2;
                    }
                    Err(Err(code)) => return Some(code),
                }
            } else {
                let msg: String = "closed, foreign or incorrect shared resource handle".into();
                if !super::map::check_mem(ctx, msg.capacity()) {
                    return Some(FAULT_MEMORY as u8);
                }
                ctx.ret_slots[0] = 1;
                ctx.ret_slots[1] = ctx.texts.len() as u64;
                ctx.texts.push(msg);
                ctx.slice_fuel -= 2;
            }
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::ZSetZrank { reverse } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let res = if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
                let member = super::binary::binary_slice_headers(&ctx.binary_headers, ctx.arg_slots[1] as usize)?;
                crate::concurrent::Registry::zset_zrank_on_slot(slot, owner, member, reverse)
            } else {
                Err("closed, foreign or incorrect shared resource handle".into())
            };
            Some(finish_result_opt_u64(ctx, res))
        }
        FastTableOp::ZSetZrange { reverse } => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let start = ctx.arg_slots[1];
            let stop = ctx.arg_slots[2];
            let slot_opt = {
                let hit = ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed());
                if !hit {
                    ctx.cached_table = reg.clone_table_slot(id);
                }
                ctx.cached_table.clone()
            };
            if let Some(slot) = slot_opt {
                let cap_hint = if stop >= start {
                    (stop - start).saturating_add(1).min(256) as usize
                } else {
                    0
                };
                let mut data = super::arena::ArenaVec::new_in(super::arena::Arena);
                let mut mem_fault = false;
                let res = crate::concurrent::Registry::zset_zrange_for_each_on_slot(
                    &slot,
                    owner,
                    start,
                    stop,
                    reverse,
                    |member, score| -> Result<(), u8> {
                        if data.is_empty() {
                            let reserve_items = cap_hint.max(16);
                            if !super::map::check_mem(ctx, reserve_items.saturating_mul(16)) {
                                mem_fault = true;
                                return Err(FAULT_MEMORY as u8);
                            }
                            data.reserve(reserve_items.saturating_mul(2));
                            super::binary::reserve_additional(ctx, reserve_items);
                        }
                        let need = size_of::<super::vec::VecHeader<u8>>()
                            + (if member.len() > super::binary::INLINE_BIN_CAP { member.len() } else { 0 });
                        if !super::map::check_mem(ctx, need) {
                            mem_fault = true;
                            return Err(FAULT_MEMORY as u8);
                        }
                        if ctx.binaries.len() + 1 > ctx.binaries.capacity()
                            || ctx.binary_headers.len() + 1 > ctx.binary_headers.capacity()
                            || ctx.binary_caps.len() + 1 > ctx.binary_caps.capacity()
                        {
                            super::binary::reserve_additional(ctx, 64);
                        }
                        let mh = super::binary::push_small_bytes_ref_prechecked(ctx, member);
                        data.push(mh);
                        data.push(score.to_bits());
                        Ok(())
                    },
                );
                if mem_fault {
                    return Some(FAULT_MEMORY as u8);
                }
                match res {
                    Ok(count) => {
                        let max_len = celc_mir::sum_layout::max_container_items().max(count);
                        let vh = super::vec::push_vec(
                            ctx,
                            super::vec::JitVec {
                                elem_slots: 2,
                                elem_shape_id: super::BINARY_F64_PAIR_PLAN_ID,
                                max_len,
                                capacity: count,
                                data: super::vec::VecStorage::Owned(data),
                            },
                        );
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = vh;
                        ctx.slice_fuel -= 2 + count as i64;
                    }
                    Err(Ok(msg)) => {
                        if !super::map::check_mem(ctx, msg.capacity()) {
                            return Some(FAULT_MEMORY as u8);
                        }
                        ctx.ret_slots[0] = 1;
                        ctx.ret_slots[1] = ctx.texts.len() as u64;
                        ctx.texts.push(msg);
                        ctx.slice_fuel -= 2;
                    }
                    Err(Err(code)) => return Some(code),
                }
            } else {
                let msg: String = "closed, foreign or incorrect shared resource handle".into();
                if !super::map::check_mem(ctx, msg.capacity()) {
                    return Some(FAULT_MEMORY as u8);
                }
                ctx.ret_slots[0] = 1;
                ctx.ret_slots[1] = ctx.texts.len() as u64;
                ctx.texts.push(msg);
                ctx.slice_fuel -= 2;
            }
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::ZSetZrangeByScore => {
            let (owner, reg) = ctx.table_registry?;
            let id = ctx.arg_slots[0];
            let min_score = f64::from_bits(ctx.arg_slots[1]);
            let max_score = f64::from_bits(ctx.arg_slots[2]);
            let limit = ctx.arg_slots[3];
            let slot_opt = {
                let hit = ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed());
                if !hit {
                    ctx.cached_table = reg.clone_table_slot(id);
                }
                ctx.cached_table.clone()
            };
            if let Some(slot) = slot_opt {
                let cap_hint = limit.min(256) as usize;
                let mut data = super::arena::ArenaVec::new_in(super::arena::Arena);
                let mut mem_fault = false;
                let res = crate::concurrent::Registry::zset_zrange_by_score_for_each_on_slot(
                    &slot,
                    owner,
                    min_score,
                    max_score,
                    limit,
                    |member, score| -> Result<(), u8> {
                        if data.is_empty() {
                            let reserve_items = cap_hint.max(16);
                            if !super::map::check_mem(ctx, reserve_items.saturating_mul(16)) {
                                mem_fault = true;
                                return Err(FAULT_MEMORY as u8);
                            }
                            data.reserve(reserve_items.saturating_mul(2));
                            super::binary::reserve_additional(ctx, reserve_items);
                        }
                        let need = size_of::<super::vec::VecHeader<u8>>()
                            + (if member.len() > super::binary::INLINE_BIN_CAP { member.len() } else { 0 });
                        if !super::map::check_mem(ctx, need) {
                            mem_fault = true;
                            return Err(FAULT_MEMORY as u8);
                        }
                        if ctx.binaries.len() + 1 > ctx.binaries.capacity()
                            || ctx.binary_headers.len() + 1 > ctx.binary_headers.capacity()
                            || ctx.binary_caps.len() + 1 > ctx.binary_caps.capacity()
                        {
                            super::binary::reserve_additional(ctx, 64);
                        }
                        let mh = super::binary::push_small_bytes_ref_prechecked(ctx, member);
                        data.push(mh);
                        data.push(score.to_bits());
                        Ok(())
                    },
                );
                if mem_fault {
                    return Some(FAULT_MEMORY as u8);
                }
                match res {
                    Ok(count) => {
                        let max_len = celc_mir::sum_layout::max_container_items().max(count);
                        let vh = super::vec::push_vec(
                            ctx,
                            super::vec::JitVec {
                                elem_slots: 2,
                                elem_shape_id: super::BINARY_F64_PAIR_PLAN_ID,
                                max_len,
                                capacity: count,
                                data: super::vec::VecStorage::Owned(data),
                            },
                        );
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = vh;
                        ctx.slice_fuel -= 2 + count as i64;
                    }
                    Err(Ok(msg)) => {
                        if !super::map::check_mem(ctx, msg.capacity()) {
                            return Some(FAULT_MEMORY as u8);
                        }
                        ctx.ret_slots[0] = 1;
                        ctx.ret_slots[1] = ctx.texts.len() as u64;
                        ctx.texts.push(msg);
                        ctx.slice_fuel -= 2;
                    }
                    Err(Err(code)) => return Some(code),
                }
            } else {
                let msg: String = "closed, foreign or incorrect shared resource handle".into();
                if !super::map::check_mem(ctx, msg.capacity()) {
                    return Some(FAULT_MEMORY as u8);
                }
                ctx.ret_slots[0] = 1;
                ctx.ret_slots[1] = ctx.texts.len() as u64;
                ctx.texts.push(msg);
                ctx.slice_fuel -= 2;
            }
            Some(if ctx.slice_fuel <= 0 { super::jit_safepoint(ctx) } else { 0 })
        }
        FastTableOp::MutexTryLock => {
            let (owner, reg) = ctx.table_registry?;
            if ctx.cached_mutex_scope.is_none() {
                let scope = host.mutex_scope()?;
                let Some(live) = scope.upgrade() else {
                    return Some(finish_result_u64(ctx, Err("mutex caller has exited".into())));
                };
                ctx.cached_mutex_scope = Some((scope, live));
            }
            let id = ctx.arg_slots[0];
            if ctx.cached_mutex.as_ref().is_none_or(|(cid, _)| *cid != id) {
                if let Some(arc) = reg.mutex_arc(id) {
                    ctx.cached_mutex = Some((id, arc));
                } else {
                    ctx.cached_mutex = None;
                    return Some(finish_result_u64(ctx, Err("closed, foreign or incorrect shared resource handle".into())));
                }
            }
            let (scope, live) = ctx.cached_mutex_scope.as_ref().unwrap();
            let (_, arc) = ctx.cached_mutex.as_ref().unwrap();
            let res = match arc.try_lock_with_live(scope, live, owner) {
                Ok(v) => Ok(v),
                Err(_) => {
                    let scope_clone = scope.clone();
                    ctx.cached_mutex = None;
                    reg.mutex_try_lock(owner, &scope_clone, id)
                }
            };
            Some(finish_result_u64(ctx, res.map(u64::from)))
        }
        FastTableOp::MutexUnlock => {
            let (_, reg) = ctx.table_registry?;
            if ctx.cached_mutex_scope.is_none() {
                let scope = host.mutex_scope()?;
                let Some(live) = scope.upgrade() else {
                    return Some(finish_result_u64(ctx, Err("mutex unlock requires the holding Handler turn".into())));
                };
                ctx.cached_mutex_scope = Some((scope, live));
            }
            let id = ctx.arg_slots[0];
            if ctx.cached_mutex.as_ref().is_none_or(|(cid, _)| *cid != id) {
                if let Some(arc) = reg.mutex_arc(id) {
                    ctx.cached_mutex = Some((id, arc));
                } else {
                    ctx.cached_mutex = None;
                    return Some(finish_result_u64(ctx, Err("closed, foreign or incorrect shared resource handle".into())));
                }
            }
            let (scope, live) = ctx.cached_mutex_scope.as_ref().unwrap();
            let (_, arc) = ctx.cached_mutex.as_ref().unwrap();
            let res = match arc.unlock_with_live(scope, live) {
                Ok(v) => Ok(v),
                Err(_) => {
                    let scope_clone = scope.clone();
                    ctx.cached_mutex = None;
                    reg.mutex_unlock(&scope_clone, id)
                }
            };
            Some(finish_result_u64(ctx, res.map(u64::from)))
        }
        FastTableOp::Generic => {
            ctx.cached_mutex = None;
            None
        }
    }
}

#[inline]
fn next_io_ticket(ctx: &mut JitContext<'_>) -> Option<crate::owned_async::AwaitTicket> {
    let next = ctx.io_ordinal.checked_add(1)?;
    ctx.io_ordinal = next;
    Some(crate::owned_async::AwaitTicket {
        invocation: ctx.io_invocation,
        ordinal: next,
        version: ctx.io_version,
        release: ctx.io_release,
    })
}

#[inline]
fn finish_result_shared_bytes(
    ctx: &mut JitContext<'_>,
    res: Result<celc_mir::sum_layout::SharedBytes, String>,
    reuse_slot: Option<u8>,
) -> u8 {
    match res {
        Ok(bytes) => {
            let cap = bytes.capacity();
            if let Some(idx) = reuse_slot {
                if let Some(slot) = ctx.io_read_bin_slots[idx as usize] {
                    let old_cap = match &ctx.binaries[slot] {
                        super::binary::CowBinary::External { data, .. } => data.capacity(),
                        super::binary::CowBinary::Inline { .. } => 0,
                        other => other.len(),
                    };
                    if cap > old_cap {
                        if !super::map::check_mem(ctx, cap - old_cap) {
                            return FAULT_MEMORY as u8;
                        }
                    } else {
                        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(old_cap - cap);
                    }
                    let view = super::binary::CowBinary::from_owned_shared(bytes);
                    super::binary::replace_view(ctx, slot, view);
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = slot as u64;
                    return 0;
                }
                if !super::map::check_mem(ctx, cap) {
                    return FAULT_MEMORY as u8;
                }
                let view = super::binary::CowBinary::from_owned_shared(bytes);
                let Some(handle) = super::binary::push_view(ctx, view) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.io_read_bin_slots[idx as usize] = Some(handle as usize);
                ctx.io_read_slots_dirty = true;
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = handle;
            } else {
                if !super::map::check_mem(ctx, cap) {
                    return FAULT_MEMORY as u8;
                }
                let view = super::binary::CowBinary::from_owned_shared(bytes);
                let Some(handle) = super::binary::push_view(ctx, view) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = handle;
            }
            0
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.texts.push(msg);
            0
        }
    }
}

fn finish_tcp_read_reply(ctx: &mut JitContext<'_>, reply: super::fiber::FiberIoReply, reuse_slot: Option<u8>) -> u8 {
    match reply {
        super::fiber::FiberIoReply::DirectReadBytes(bytes) => {
            finish_result_shared_bytes(ctx, Ok(bytes), reuse_slot)
        }
        super::fiber::FiberIoReply::DirectBytesRes(res) => {
            finish_result_shared_bytes(ctx, res, reuse_slot)
        }
        super::fiber::FiberIoReply::HostPayload(super::Value::Ok(inner)) => match crate::unbox_value(inner) {
            super::Value::Bytes(bytes) => finish_result_shared_bytes(ctx, Ok(bytes), reuse_slot),
            _ => FAULT_INVALID_VALUE as u8,
        },
        super::fiber::FiberIoReply::HostPayload(super::Value::Err(inner)) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => finish_result_shared_bytes(ctx, Err(msg), reuse_slot),
            _ => FAULT_INVALID_VALUE as u8,
        },
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn finish_tcp_write_reply(ctx: &mut JitContext<'_>, reply: super::fiber::FiberIoReply) -> u8 {
    match reply {
        super::fiber::FiberIoReply::DirectU64(res) => finish_result_u64(ctx, res),
        super::fiber::FiberIoReply::HostPayload(super::Value::Ok(inner)) => match crate::unbox_value(inner) {
            super::Value::U64(n) => finish_result_u64(ctx, Ok(n)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        super::fiber::FiberIoReply::HostPayload(super::Value::Err(inner)) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => finish_result_u64(ctx, Err(msg)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn map_direct_io_fault(ctx: &mut JitContext<'_>, fault: Fault) -> u8 {
    match fault {
        Fault::Cancelled => { ctx.fault = super::FAULT_CANCELLED; super::FAULT_CANCELLED as u8 }
        Fault::DeadlineExceeded => { ctx.fault = super::FAULT_DEADLINE; super::FAULT_DEADLINE as u8 }
        Fault::MemoryExceeded => { ctx.fault = FAULT_MEMORY; FAULT_MEMORY as u8 }
        Fault::Exception { class, reason } => {
            let atoms = super::builtin_exc_atoms();
            let cls_raw = celc_mir::atom::AtomId::try_intern(&class)
                .map_or(atoms.exit, |a| a.raw());
            let rsn_raw = celc_mir::atom::AtomId::try_intern(&reason)
                .map_or(atoms.badarg, |a| a.raw());
            ctx.exc_class = cls_raw;
            ctx.exc_reason_atom = rsn_raw;
            ctx.exc_trace.clear();
            let code = match class.as_str() {
                "exit" => super::FAULT_EXIT,
                "throw" => super::FAULT_THROW,
                _ => super::FAULT_USER_RAISE,
            };
            ctx.fault = code;
            code as u8
        }
        Fault::InvalidPlan(m) | Fault::InvalidValue(m) => {
            ctx.codec_error = Some(m);
            FAULT_HOST_CALL as u8
        }
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn fast_direct_tcp_read(ctx: &mut JitContext<'_>, reuse_slot: Option<u8>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct tcp host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let limit_u64 = ctx.arg_slots[1];
    let limit = limit_u64 as usize;
    ctx.slice_fuel -= 1;
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let deadline = ctx.has_deadline.then_some(ctx.deadline);
    match host.tcp_read_or_arm_inline(handle, limit, ticket, deadline) {
        Ok(crate::owned_async::TcpReadInlineOutcome::Immediate(bytes)) => {
            finish_result_shared_bytes(ctx, Ok(bytes), reuse_slot)
        }
        Ok(crate::owned_async::TcpReadInlineOutcome::ImmediateInline { len, buf }) => {
            let slice = &buf[..len as usize];
            if let Some(idx) = reuse_slot {
                if let Some(slot) = ctx.io_read_bin_slots[idx as usize] {
                    if slice.len() <= super::binary::INLINE_BIN_CAP {
                        if let super::binary::CowBinary::Inline { len: ilen, buf: ibuf } = &mut ctx.binaries[slot] {
                            ibuf.write_at(0, slice);
                            *ilen = len;
                            ctx.binary_headers[slot] = super::vec::VecHeader {
                                ptr: ibuf.as_ptr(),
                                len: len as u64,
                            };
                            ctx.binary_caps[slot] = 0;
                        } else {
                            let old_cap = match &ctx.binaries[slot] {
                                super::binary::CowBinary::External { data, .. } => data.capacity(),
                                super::binary::CowBinary::Inline { .. } => 0,
                                other => other.len(),
                            };
                            ctx.heap_bytes = ctx.heap_bytes.saturating_sub(old_cap);
                            super::binary::replace_view(ctx, slot, super::binary::CowBinary::from_slice(slice));
                        }
                    } else {
                        let old_cap = match &ctx.binaries[slot] {
                            super::binary::CowBinary::External { data, .. } => data.capacity(),
                            super::binary::CowBinary::Inline { .. } => 0,
                            other => other.len(),
                        };
                        ctx.heap_bytes = ctx.heap_bytes.saturating_sub(old_cap);
                        super::binary::replace_view(ctx, slot, super::binary::CowBinary::from_slice(slice));
                    }
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = slot as u64;
                    return 0;
                }
                let Some(handle) = super::binary::push_slice(ctx, slice) else {
                    return FAULT_MEMORY as u8;
                };
                ctx.io_read_bin_slots[idx as usize] = Some(handle as usize);
                ctx.io_read_slots_dirty = true;
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = handle;
                return 0;
            }
            let Some(handle) = super::binary::push_slice(ctx, slice) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
            0
        }
        Ok(crate::owned_async::TcpReadInlineOutcome::Armed) => {
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitDirectTcp { ticket, is_read: true },
            ) {
                Ok(reply) => finish_tcp_read_reply(ctx, reply, reuse_slot),
                Err(code) => code,
            }
        }
        Ok(crate::owned_async::TcpReadInlineOutcome::Fallback) => {
            let result_shape = Arc::new(ValueShape::Result(
                Box::new(ValueShape::Binary),
                Box::new(ValueShape::HeapText),
            ));
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee: celc_async_mir::builtins::TCP_READ,
                    args: vec![super::Value::U64(handle), super::Value::U64(limit_u64)],
                    result_shape,
                    partial_write: None,
                },
            ) {
                Ok(reply) => finish_tcp_read_reply(ctx, reply, reuse_slot),
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

#[inline]
fn finish_result_bool(ctx: &mut JitContext<'_>, res: Result<bool, String>) -> u8 {
    match res {
        Ok(b) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::from(b);
            0
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.texts.push(msg);
            0
        }
    }
}

fn finish_tcp_bool_reply(ctx: &mut JitContext<'_>, reply: super::fiber::FiberIoReply) -> u8 {
    match reply {
        super::fiber::FiberIoReply::DirectBool(res) => finish_result_bool(ctx, res),
        super::fiber::FiberIoReply::HostPayload(super::Value::Ok(inner)) => match crate::unbox_value(inner) {
            super::Value::Bool(b) => finish_result_bool(ctx, Ok(b)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        super::fiber::FiberIoReply::HostPayload(super::Value::Err(inner)) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => finish_result_bool(ctx, Err(msg)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn fast_direct_tcp_close(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct tcp host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    ctx.slice_fuel -= 1;
    if let Some(closed) = host.tcp_close_inline(handle) {
        return finish_result_bool(ctx, Ok(closed));
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::Bool),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::TCP_CLOSE,
            args: vec![super::Value::U64(handle)],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_tcp_bool_reply(ctx, reply),
        Err(code) => code,
    }
}

fn fast_direct_tcp_set_nodelay(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct tcp host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let enabled = ctx.arg_slots[1] != 0;
    ctx.slice_fuel -= 1;
    if let Some(ok) = host.tcp_set_nodelay_inline(handle, enabled) {
        return finish_result_bool(ctx, Ok(ok));
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::Bool),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::TCP_SET_NODELAY,
            args: vec![super::Value::U64(handle), super::Value::Bool(enabled)],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_tcp_bool_reply(ctx, reply),
        Err(code) => code,
    }
}

fn fast_direct_tcp_connect(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct tcp host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let addr_handle = ctx.arg_slots[0];
    ctx.slice_fuel -= 1;
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let deadline = ctx.has_deadline.then_some(ctx.deadline);
    let Some(addr_str) = super::text::resolve_str(ctx, addr_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let outcome = host.tcp_connect_or_arm_inline(addr_str, ticket, deadline);
    match outcome {
        Ok(crate::owned_async::TcpConnectInlineOutcome::Immediate(handle)) => {
            finish_result_u64(ctx, Ok(handle))
        }
        Ok(crate::owned_async::TcpConnectInlineOutcome::Err(msg)) => {
            finish_result_u64(ctx, Err(msg))
        }
        Ok(crate::owned_async::TcpConnectInlineOutcome::Armed) => {
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitDirectTcp { ticket, is_read: false },
            ) {
                Ok(reply) => finish_tcp_write_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Ok(crate::owned_async::TcpConnectInlineOutcome::Fallback) => {
            let addr_owned = super::text::resolve_str(ctx, addr_handle).unwrap_or("").to_owned();
            let result_shape = Arc::new(ValueShape::Result(
                Box::new(ValueShape::U64),
                Box::new(ValueShape::HeapText),
            ));
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee: celc_async_mir::builtins::TCP_CONNECT,
                    args: vec![super::Value::Text(addr_owned)],
                    result_shape,
                    partial_write: None,
                },
            ) {
                Ok(reply) => finish_tcp_write_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

fn finish_result_opt_shared_bytes(
    ctx: &mut JitContext<'_>,
    res: Result<Option<celc_mir::sum_layout::SharedBytes>, String>,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::MAX;
            0
        }
        Ok(Some(bytes)) => {
            let cap = bytes.capacity();
            if !super::map::check_mem(ctx, cap) {
                return FAULT_MEMORY as u8;
            }
            let view = super::binary::CowBinary::from_owned_shared(bytes);
            let Some(handle) = super::binary::push_view(ctx, view) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
            0
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.texts.push(msg);
            0
        }
    }
}

fn finish_store_opt_bytes_reply(
    ctx: &mut JitContext<'_>,
    reply: super::fiber::FiberIoReply,
) -> u8 {
    match reply {
        super::fiber::FiberIoReply::DirectOptBytes(res) => finish_result_opt_shared_bytes(ctx, res),
        super::fiber::FiberIoReply::HostPayload(super::Value::Ok(inner)) => match crate::unbox_value(inner) {
            super::Value::None => finish_result_opt_shared_bytes(ctx, Ok(None)),
            super::Value::Some(b) => match crate::unbox_value(b) {
                super::Value::Bytes(bytes) => finish_result_opt_shared_bytes(ctx, Ok(Some(bytes))),
                _ => FAULT_INVALID_VALUE as u8,
            },
            _ => FAULT_INVALID_VALUE as u8,
        },
        super::fiber::FiberIoReply::HostPayload(super::Value::Err(inner)) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => finish_result_opt_shared_bytes(ctx, Err(msg)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn finish_result_vec_strings(
    ctx: &mut JitContext<'_>,
    res: Result<Vec<String>, String>,
) -> u8 {
    match res {
        Ok(items) => {
            let count = items.len();
            let Some(mut data) = super::vec::try_alloc_words(ctx, count) else {
                return FAULT_MEMORY as u8;
            };
            for s in items {
                if !super::map::check_mem(ctx, s.capacity()) {
                    return FAULT_MEMORY as u8;
                }
                let th = ctx.texts.len() as u64;
                ctx.texts.push(s);
                data.push(th);
            }
            let max_len = celc_mir::sum_layout::max_container_items().max(count);
            let vh = super::vec::push_vec(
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
            ctx.ret_slots[1] = vh;
            0
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.texts.push(msg);
            0
        }
    }
}

fn finish_dns_resolve_reply(
    ctx: &mut JitContext<'_>,
    reply: super::fiber::FiberIoReply,
) -> u8 {
    match reply {
        super::fiber::FiberIoReply::DirectVecStrings(res) => finish_result_vec_strings(ctx, res),
        super::fiber::FiberIoReply::HostPayload(super::Value::Ok(inner)) => match crate::unbox_value(inner) {
            super::Value::Vector { elements, .. } => {
                let mut out = Vec::with_capacity(elements.len());
                for elem in elements.iter() {
                    let super::Value::Text(s) = elem else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    out.push(s.clone());
                }
                finish_result_vec_strings(ctx, Ok(out))
            }
            _ => FAULT_INVALID_VALUE as u8,
        },
        super::fiber::FiberIoReply::HostPayload(super::Value::Err(inner)) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => finish_result_vec_strings(ctx, Err(msg)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn finish_result_single_str(ctx: &mut JitContext<'_>, s: &str) -> u8 {
    let th = if !ctx.texts.is_empty() && ctx.texts[ctx.texts.len() - 1] == s {
        ctx.texts.clone_slot(ctx.texts.len() - 1).unwrap_or_else(|| {
            let id = ctx.texts.len() as u64;
            ctx.texts.push(s.to_owned());
            id
        })
    } else {
        if !super::map::check_mem(ctx, s.len()) {
            return FAULT_MEMORY as u8;
        }
        let id = ctx.texts.len() as u64;
        ctx.texts.push(s.to_owned());
        id
    };
    let Some(mut data) = super::vec::try_alloc_words(ctx, 1) else {
        return FAULT_MEMORY as u8;
    };
    data.push(th);
    let max_len = celc_mir::sum_layout::max_container_items().max(1);
    let vh = super::vec::push_vec(
        ctx,
        super::vec::JitVec {
            elem_slots: 1,
            elem_shape_id: super::TEXT_SINGLE_PLAN_ID,
            max_len,
            capacity: 1,
            data: super::vec::VecStorage::Owned(data),
        },
    );
    ctx.ret_slots[0] = 0;
    ctx.ret_slots[1] = vh;
    0
}

fn fast_direct_dns_resolve(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct dns host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let host_handle = ctx.arg_slots[0];
    let port = ctx.arg_slots[1];
    ctx.slice_fuel -= 1;
    let Some(host_str) = super::text::resolve_str(ctx, host_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let mut stack_buf = [0u8; 64];
    if let Some(outcome) = host.dns_resolve_inline_buf(host_str, port, &mut stack_buf) {
        return match outcome {
            Ok(len) => {
                let s = unsafe { std::str::from_utf8_unchecked(&stack_buf[..len]) };
                finish_result_single_str(ctx, s)
            }
            Err(fault) => map_direct_io_fault(ctx, fault),
        };
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let host_owned = super::text::resolve_str(ctx, host_handle).unwrap_or("").to_owned();
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::Vector(Box::new(ValueShape::HeapText))),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::DNS_RESOLVE,
            args: vec![super::Value::Text(host_owned), super::Value::U64(port)],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_dns_resolve_reply(ctx, reply),
        Err(code) => code,
    }
}

fn fast_direct_store_get(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct store host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let key_handle = ctx.arg_slots[1] as usize;
    ctx.slice_fuel -= 1;
    super::binary::sync_binary_len(ctx, key_handle);
    let Some(bin) = ctx.binaries.get(key_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    if let Some(outcome) = host.store_get_inline(handle, bin.as_slice()) {
        return match outcome {
            Ok(res) => finish_result_opt_shared_bytes(ctx, res),
            Err(fault) => map_direct_io_fault(ctx, fault),
        };
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let shared_key = super::binary::export_shared_bytes(ctx, key_handle);
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::Option(Box::new(ValueShape::Binary))),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::STORE_GET,
            args: vec![super::Value::U64(handle), super::Value::Bytes(shared_key)],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_store_opt_bytes_reply(ctx, reply),
        Err(code) => code,
    }
}

fn fast_direct_store_read(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct store host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let seq = ctx.arg_slots[1];
    ctx.slice_fuel -= 1;
    if let Some(outcome) = host.store_read_inline(handle, seq) {
        return match outcome {
            Ok(res) => finish_result_opt_shared_bytes(ctx, res),
            Err(fault) => map_direct_io_fault(ctx, fault),
        };
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::Option(Box::new(ValueShape::Binary))),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::STORE_READ,
            args: vec![super::Value::U64(handle), super::Value::U64(seq)],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_store_opt_bytes_reply(ctx, reply),
        Err(code) => code,
    }
}

fn fast_direct_store_put(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct store host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let key_handle = ctx.arg_slots[1] as usize;
    let val_handle = ctx.arg_slots[2] as usize;
    ctx.slice_fuel -= 1;
    super::binary::sync_binary_len(ctx, key_handle);
    super::binary::sync_binary_len(ctx, val_handle);
    let (Some(key_bin), Some(val_bin)) = (ctx.binaries.get(key_handle), ctx.binaries.get(val_handle)) else {
        return FAULT_INVALID_VALUE as u8;
    };
    if let Some(outcome) = host.store_put_inline(handle, key_bin.as_slice(), val_bin.as_slice()) {
        return match outcome {
            Ok(res) => finish_result_bool(ctx, res),
            Err(fault) => map_direct_io_fault(ctx, fault),
        };
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let shared_key = super::binary::export_shared_bytes(ctx, key_handle);
    let shared_val = super::binary::export_shared_bytes(ctx, val_handle);
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::Bool),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::STORE_PUT,
            args: vec![
                super::Value::U64(handle),
                super::Value::Bytes(shared_key),
                super::Value::Bytes(shared_val),
            ],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_tcp_bool_reply(ctx, reply),
        Err(code) => code,
    }
}

fn fast_direct_store_append(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct store host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let val_handle = ctx.arg_slots[1] as usize;
    ctx.slice_fuel -= 1;
    super::binary::sync_binary_len(ctx, val_handle);
    let Some(val_bin) = ctx.binaries.get(val_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    if let Some(outcome) = host.store_append_inline(handle, val_bin.as_slice()) {
        return match outcome {
            Ok(res) => finish_result_u64(ctx, res),
            Err(fault) => map_direct_io_fault(ctx, fault),
        };
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let shared_val = super::binary::export_shared_bytes(ctx, val_handle);
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::U64),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::STORE_APPEND,
            args: vec![super::Value::U64(handle), super::Value::Bytes(shared_val)],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_tcp_write_reply(ctx, reply),
        Err(code) => code,
    }
}

fn fast_direct_store_remove(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct store host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let key_handle = ctx.arg_slots[1] as usize;
    ctx.slice_fuel -= 1;
    super::binary::sync_binary_len(ctx, key_handle);
    let Some(key_bin) = ctx.binaries.get(key_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    if let Some(outcome) = host.store_remove_inline(handle, key_bin.as_slice()) {
        return match outcome {
            Ok(res) => finish_result_bool(ctx, res),
            Err(fault) => map_direct_io_fault(ctx, fault),
        };
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let shared_key = super::binary::export_shared_bytes(ctx, key_handle);
    let result_shape = Arc::new(ValueShape::Result(
        Box::new(ValueShape::Bool),
        Box::new(ValueShape::HeapText),
    ));
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::FallbackAwait {
            ticket,
            callee: celc_async_mir::builtins::STORE_REMOVE,
            args: vec![super::Value::U64(handle), super::Value::Bytes(shared_key)],
            result_shape,
            partial_write: None,
        },
    ) {
        Ok(reply) => finish_tcp_bool_reply(ctx, reply),
        Err(code) => code,
    }
}

fn finish_result_udp_recv(
    ctx: &mut JitContext<'_>,
    res: Result<(String, u64, celc_mir::sum_layout::SharedBytes), String>,
) -> u8 {
    match res {
        Ok((from_ip, from_port, bytes)) => {
            let cap = bytes.capacity();
            if !super::map::check_mem(ctx, from_ip.capacity().saturating_add(cap)) {
                return FAULT_MEMORY as u8;
            }
            let view = super::binary::CowBinary::from_owned_shared(bytes);
            let Some(bin_handle) = super::binary::push_view(ctx, view) else {
                return FAULT_MEMORY as u8;
            };
            let ip_handle = ctx.texts.len() as u64;
            ctx.texts.push(from_ip);
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = ip_handle;
            ctx.ret_slots[2] = from_port;
            ctx.ret_slots[3] = bin_handle;
            0
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
            ctx.texts.push(msg);
            0
        }
    }
}

fn finish_udp_recv_reply(
    ctx: &mut JitContext<'_>,
    reply: super::fiber::FiberIoReply,
) -> u8 {
    match reply {
        super::fiber::FiberIoReply::DirectUdpPacket(res) => finish_result_udp_recv(ctx, res),
        super::fiber::FiberIoReply::HostPayload(super::Value::Ok(inner)) => match crate::unbox_value(inner) {
            super::Value::Record(mut fields) if fields.len() == 3 => {
                let bytes = match fields.pop() {
                    Some(super::Value::Bytes(b)) => b,
                    _ => return FAULT_INVALID_VALUE as u8,
                };
                let port = match fields.pop() {
                    Some(super::Value::U64(p)) => p,
                    _ => return FAULT_INVALID_VALUE as u8,
                };
                let ip = match fields.pop() {
                    Some(super::Value::Text(s)) => s,
                    _ => return FAULT_INVALID_VALUE as u8,
                };
                finish_result_udp_recv(ctx, Ok((ip, port, bytes)))
            }
            _ => FAULT_INVALID_VALUE as u8,
        },
        super::fiber::FiberIoReply::HostPayload(super::Value::Err(inner)) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => finish_result_udp_recv(ctx, Err(msg)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn fast_direct_udp_send(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct udp host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let ip_handle = ctx.arg_slots[1];
    let port = ctx.arg_slots[2];
    let bin_handle = ctx.arg_slots[3] as usize;
    ctx.slice_fuel -= 1;
    super::binary::sync_binary_len(ctx, bin_handle);
    let Some(ip_str) = super::text::resolve_str(ctx, ip_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let Some(bin) = ctx.binaries.get(bin_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    match host.udp_send_inline(handle, ip_str, port, bin.as_slice()) {
        Ok(crate::owned_async::UdpSendInlineOutcome::Immediate(written)) => {
            finish_result_u64(ctx, Ok(written))
        }
        Ok(crate::owned_async::UdpSendInlineOutcome::Err(msg)) => {
            finish_result_u64(ctx, Err(msg))
        }
        Ok(crate::owned_async::UdpSendInlineOutcome::Fallback) => {
            let Some(ticket) = next_io_ticket(ctx) else {
                ctx.codec_error = Some("await ticket exhausted".into());
                return FAULT_HOST_CALL as u8;
            };
            let ip_owned = super::text::resolve_str(ctx, ip_handle).unwrap_or("").to_owned();
            let shared_bytes = super::binary::export_shared_bytes(ctx, bin_handle);
            let result_shape = Arc::new(ValueShape::Result(
                Box::new(ValueShape::U64),
                Box::new(ValueShape::HeapText),
            ));
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee: celc_async_mir::builtins::UDP_SEND,
                    args: vec![
                        super::Value::U64(handle),
                        super::Value::Text(ip_owned),
                        super::Value::U64(port),
                        super::Value::Bytes(shared_bytes),
                    ],
                    result_shape,
                    partial_write: None,
                },
            ) {
                Ok(reply) => finish_tcp_write_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

fn fast_direct_udp_recv(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct udp host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let requested = ctx.arg_slots[1];
    ctx.slice_fuel -= 1;
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let deadline = ctx.has_deadline.then_some(ctx.deadline);
    match host.udp_recv_or_arm_inline(handle, requested, ticket, deadline) {
        Ok(crate::owned_async::UdpRecvInlineOutcome::Immediate { from_ip, from_port, bytes }) => {
            finish_result_udp_recv(ctx, Ok((from_ip, from_port, bytes)))
        }
        Ok(crate::owned_async::UdpRecvInlineOutcome::Err(msg)) => {
            finish_result_udp_recv(ctx, Err(msg))
        }
        Ok(crate::owned_async::UdpRecvInlineOutcome::Armed) => {
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitDirectTcp { ticket, is_read: true },
            ) {
                Ok(reply) => finish_udp_recv_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Ok(crate::owned_async::UdpRecvInlineOutcome::Fallback) => {
            let result_shape = Arc::new(ValueShape::Result(
                Box::new(ValueShape::tuple([
                    ValueShape::HeapText,
                    ValueShape::U64,
                    ValueShape::Binary,
                ])),
                Box::new(ValueShape::HeapText),
            ));
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee: celc_async_mir::builtins::UDP_RECV,
                    args: vec![super::Value::U64(handle), super::Value::U64(requested)],
                    result_shape,
                    partial_write: None,
                },
            ) {
                Ok(reply) => finish_udp_recv_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

fn finish_result_binaries_iter<I>(
    ctx: &mut JitContext<'_>,
    res: Result<I, String>,
) -> u8
where
    I: ExactSizeIterator<Item = celc_mir::sum_layout::SharedBytes>,
{
    match res {
        Ok(items) => {
            let count = items.len();
            let Some(mut data) = super::vec::try_alloc_words(ctx, count) else {
                return FAULT_MEMORY as u8;
            };
            super::binary::reserve_additional(ctx, count);
            for bytes in items {
                let cap = bytes.capacity();
                if !super::map::check_mem(ctx, cap) {
                    return FAULT_MEMORY as u8;
                }
                let view = super::binary::CowBinary::from_owned_shared(bytes);
                let Some(bh) = super::binary::push_view(ctx, view) else {
                    return FAULT_MEMORY as u8;
                };
                data.push(bh);
            }
            let max_len = celc_mir::sum_layout::max_container_items().max(count);
            let vh = super::vec::push_vec(
                ctx,
                super::vec::JitVec {
                    elem_slots: 1,
                    elem_shape_id: super::BINARY_SINGLE_PLAN_ID,
                    max_len,
                    capacity: count,
                    data: super::vec::VecStorage::Owned(data),
                },
            );
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = vh;
            0
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.texts.push(msg);
            0
        }
    }
}

#[inline]
fn finish_result_vec_binaries(
    ctx: &mut JitContext<'_>,
    res: Result<Vec<celc_mir::sum_layout::SharedBytes>, String>,
) -> u8 {
    finish_result_binaries_iter(ctx, res.map(Vec::into_iter))
}

fn finish_value_vector_binaries(
    ctx: &mut JitContext<'_>,
    mut elements: celc_mir::sum_layout::SharedVec,
) -> Option<u8> {
    if !elements.iter().all(|e| matches!(e, super::Value::Bytes(_))) {
        return None;
    }
    Some(if elements.is_empty() {
        finish_result_binaries_iter(ctx, Ok(std::iter::empty()))
    } else if elements.is_unique() {
        finish_result_binaries_iter(
            ctx,
            Ok(elements.make_mut().drain(..).map(|e| match e {
                super::Value::Bytes(b) => b,
                _ => unreachable!(),
            })),
        )
    } else {
        finish_result_binaries_iter(
            ctx,
            Ok(elements.as_slice().iter().map(|e| match e {
                super::Value::Bytes(b) => b.clone(),
                _ => unreachable!(),
            })),
        )
    })
}

fn finish_ws_recv_reply(
    ctx: &mut JitContext<'_>,
    reply: super::fiber::FiberIoReply,
) -> u8 {
    match reply {
        super::fiber::FiberIoReply::DirectVecBytes(res) => finish_result_vec_binaries(ctx, res),
        super::fiber::FiberIoReply::HostPayload(super::Value::Ok(inner)) => match crate::unbox_value(inner) {
            super::Value::Vector { elements, .. } => {
                finish_value_vector_binaries(ctx, elements).unwrap_or(FAULT_INVALID_VALUE as u8)
            }
            _ => FAULT_INVALID_VALUE as u8,
        },
        super::fiber::FiberIoReply::HostPayload(super::Value::Err(inner)) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => finish_result_vec_binaries(ctx, Err(msg)),
            _ => FAULT_INVALID_VALUE as u8,
        },
        _ => FAULT_INVALID_VALUE as u8,
    }
}

fn fast_direct_ws_send(ctx: &mut JitContext<'_>) -> u8 {
    let Some(_host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct ws host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let opcode = ctx.arg_slots[1];
    let bin_handle = ctx.arg_slots[2] as usize;
    ctx.slice_fuel -= 1;
    if bin_handle >= ctx.binaries.len() {
        return FAULT_INVALID_VALUE as u8;
    }
    let shared_body = super::binary::export_shared_bytes(ctx, bin_handle);
    let outcome = if shared_body.len() > 4 * 1024 * 1024 {
        Ok(crate::owned_async::WsSendInlineOutcome::Fallback)
    } else {
        let host = ctx.table_point_host.unwrap();
        host.ws_send_inline(handle, opcode, &shared_body)
    };
    match outcome {
        Ok(crate::owned_async::WsSendInlineOutcome::Immediate(ok)) => {
            finish_result_bool(ctx, Ok(ok))
        }
        Ok(crate::owned_async::WsSendInlineOutcome::Err(msg)) => {
            finish_result_bool(ctx, Err(msg))
        }
        Ok(crate::owned_async::WsSendInlineOutcome::Fallback) => {
            let Some(ticket) = next_io_ticket(ctx) else {
                ctx.codec_error = Some("await ticket exhausted".into());
                return FAULT_HOST_CALL as u8;
            };
            let result_shape = Arc::new(ValueShape::Result(
                Box::new(ValueShape::Bool),
                Box::new(ValueShape::HeapText),
            ));
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee: celc_async_mir::builtins::WS_SEND,
                    args: vec![
                        super::Value::U64(handle),
                        super::Value::U64(opcode),
                        super::Value::Bytes(shared_body),
                    ],
                    result_shape,
                    partial_write: None,
                },
            ) {
                Ok(reply) => finish_tcp_bool_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

fn fast_direct_ws_recv(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct ws host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    ctx.slice_fuel -= 1;
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let deadline = ctx.has_deadline.then_some(ctx.deadline);
    match host.ws_recv_or_arm_inline(handle, ticket, deadline) {
        Ok(crate::owned_async::WsRecvInlineOutcome::Immediate { opcode, body }) => {
            finish_result_binaries_iter(
                ctx,
                Ok([
                    celc_mir::sum_layout::SharedBytes::from([opcode].as_slice()),
                    body,
                ]
                .into_iter()),
            )
        }
        Ok(crate::owned_async::WsRecvInlineOutcome::Err(msg)) => {
            finish_result_vec_binaries(ctx, Err(msg))
        }
        Ok(crate::owned_async::WsRecvInlineOutcome::Armed) => {
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitDirectTcp { ticket, is_read: true },
            ) {
                Ok(reply) => finish_ws_recv_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Ok(crate::owned_async::WsRecvInlineOutcome::Fallback) => {
            let result_shape = Arc::new(ValueShape::Result(
                Box::new(ValueShape::Vector(Box::new(ValueShape::Binary))),
                Box::new(ValueShape::HeapText),
            ));
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee: celc_async_mir::builtins::WS_RECV,
                    args: vec![super::Value::U64(handle)],
                    result_shape,
                    partial_write: None,
                },
            ) {
                Ok(reply) => finish_ws_recv_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

fn finish_generic_value_reply(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    val: super::Value,
) -> u8 {
    let mut encoded = Vec::new();
    if super::encode_entry_value(ctx, shape, &val, &mut encoded).is_none() {
        return if ctx.fault != super::FAULT_NONE {
            ctx.fault as u8
        } else {
            FAULT_INVALID_VALUE as u8
        };
    }
    if encoded.len() > ctx.ret_slots.len() {
        return FAULT_INVALID_VALUE as u8;
    }
    ctx.ret_slots[..encoded.len()].copy_from_slice(&encoded);
    0
}

fn fast_direct_sleep_ms(ctx: &mut JitContext<'_>) -> u8 {
    if !ctx.stackless_proc_mode {
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let control = super::jit_safepoint(ctx);
            if control != 0 {
                return control;
            }
        }
    }
    let Some(&ms) = ctx.arg_slots.first() else {
        return FAULT_INVALID_VALUE as u8;
    };
    if ms == 0 {
        return 0;
    }
    if ctx.stackless_proc_mode {
        let Some(host) = ctx.table_point_host else {
            return FAULT_HOST_CALL as u8;
        };
        let inv = ctx.io_invocation.max(1);
        let mut ord = ctx.io_ordinal;
        let ver = ctx.io_version;
        let rel = ctx.io_release;
        let mut alloc_ticket = || -> Option<crate::owned_async::AwaitTicket> {
            ord = ord.checked_add(1)?;
            Some(crate::owned_async::AwaitTicket {
                invocation: inv,
                ordinal: ord,
                version: ver,
                release: rel,
            })
        };
        let res = host.proc_sleep_park_inline(ms, &mut alloc_ticket);
        ctx.io_ordinal = ord;
        return match res {
            Ok(()) => super::STATUS_PROC_PARKED,
            Err(fault) => map_direct_io_fault(ctx, fault),
        };
    }
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    match super::fiber::suspend_for_io(
        ctx,
        super::fiber::FiberYieldKind::AwaitProc {
            ticket,
            result_shape: None,
            request: Some((
                celc_async_mir::builtins::SLEEP_MS.to_owned(),
                vec![super::Value::U64(ms)],
            )),
        },
    ) {
        Ok(super::fiber::FiberIoReply::None) => 0,
        Ok(_) => FAULT_INVALID_VALUE as u8,
        Err(code) => code,
    }
}

#[inline]
fn try_fast_direct_proc_words(
    ctx: &mut JitContext<'_>,
    call: &Call,
    fast_op: crate::owned_async::ProcFastOp,
    callee: &str,
    arg_words_len: usize,
    ret_words_len: usize,
    spawn_variant_words: Option<&[u16]>,
) -> Option<u8> {
    if !ctx.stackless_proc_mode {
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let control = super::jit_safepoint(ctx);
            if control != 0 {
                return Some(control);
            }
        }
    }
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some(format!("C1M process host not attached for {callee}"));
        return Some(FAULT_HOST_CALL as u8);
    };
    let eff_arg_len = if let Some(vtable) = spawn_variant_words {
        let tag_slot = if matches!(fast_op, crate::owned_async::ProcFastOp::GsStart) { 1 } else { 0 };
        ctx.arg_slots
            .get(tag_slot)
            .and_then(|&t| vtable.get(t as usize))
            .map_or(arg_words_len, |&w| (w as usize).min(arg_words_len))
    } else {
        arg_words_len
    };
    if eff_arg_len > ctx.arg_slots.len() || ret_words_len > ctx.ret_slots.len() {
        return Some(FAULT_INVALID_VALUE as u8);
    }
    #[cold]
    #[inline(never)]
    fn call_large_proc_words(
        ctx: &mut JitContext<'_>,
        host: &dyn crate::owned_async::DirectSendHost,
        fast_op: crate::owned_async::ProcFastOp,
        callee: &str,
        eff_arg_len: usize,
        ret_words_len: usize,
    ) -> Result<Result<crate::owned_async::ProcWordsOutcome, crate::Fault>, ()> {
        let mut arg_spill = Vec::with_capacity(eff_arg_len);
        arg_spill.extend_from_slice(&ctx.arg_slots[..eff_arg_len]);
        let mut ret_spill = vec![0u64; ret_words_len];
        let inv = if ctx.stackless_proc_mode { ctx.io_invocation.max(1) } else { ctx.io_invocation };
        let mut ord = ctx.io_ordinal;
        let ver = ctx.io_version;
        let rel = ctx.io_release;
        let mut alloc_ticket = || -> Option<crate::owned_async::AwaitTicket> {
            if inv == 0 {
                return None;
            }
            ord = ord.checked_add(1)?;
            Some(crate::owned_async::AwaitTicket {
                invocation: inv,
                ordinal: ord,
                version: ver,
                release: rel,
            })
        };
        let res = if ctx.stackless_proc_mode {
            Ok(host.proc_op_words_inline(
                fast_op,
                callee,
                arg_spill.as_slice(),
                ret_spill.as_mut_slice(),
                ctx,
                &mut alloc_ticket,
            ))
        } else {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                host.proc_op_words_inline(
                    fast_op,
                    callee,
                    arg_spill.as_slice(),
                    ret_spill.as_mut_slice(),
                    ctx,
                    &mut alloc_ticket,
                )
            }))
            .map_err(|_| ())
        }?;
        ctx.io_ordinal = ord;
        if matches!(res, Ok(crate::owned_async::ProcWordsOutcome::Ready { .. })) && ret_words_len > 0 {
            ctx.ret_slots[..ret_words_len].copy_from_slice(&ret_spill[..ret_words_len]);
        }
        Ok(res)
    }

    let words_res = if eff_arg_len <= 16 && ret_words_len <= 16 {
        let mut arg_small = [std::mem::MaybeUninit::<u64>::uninit(); 16];
        let arg_buf: &[u64] = if eff_arg_len == 0 {
            &[]
        } else {
            let src_ptr = ctx.arg_slots.as_ptr();
            let dst_ptr = arg_small.as_mut_ptr().cast::<u64>();
            unsafe {
                std::ptr::copy_nonoverlapping(src_ptr, dst_ptr, eff_arg_len);
                std::slice::from_raw_parts(dst_ptr, eff_arg_len)
            }
        };
        let mut ret_small = [0u64; 16];
        let ret_buf: &mut [u64] = if ret_words_len == 0 {
            &mut []
        } else {
            &mut ret_small[..ret_words_len]
        };
        let inv = if ctx.stackless_proc_mode { ctx.io_invocation.max(1) } else { ctx.io_invocation };
        let mut ord = ctx.io_ordinal;
        let ver = ctx.io_version;
        let rel = ctx.io_release;
        let mut alloc_ticket = || -> Option<crate::owned_async::AwaitTicket> {
            if inv == 0 {
                return None;
            }
            ord = ord.checked_add(1)?;
            Some(crate::owned_async::AwaitTicket {
                invocation: inv,
                ordinal: ord,
                version: ver,
                release: rel,
            })
        };
        let res = if ctx.stackless_proc_mode {
            host.proc_op_words_inline(fast_op, callee, arg_buf, ret_buf, ctx, &mut alloc_ticket)
        } else {
            let Ok(r) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                host.proc_op_words_inline(fast_op, callee, arg_buf, ret_buf, ctx, &mut alloc_ticket)
            })) else {
                return Some(super::FAULT_TRAP as u8);
            };
            r
        };
        ctx.io_ordinal = ord;
        if matches!(res, Ok(crate::owned_async::ProcWordsOutcome::Ready { .. })) && ret_words_len > 0 {
            ctx.ret_slots[..ret_words_len].copy_from_slice(&ret_buf[..ret_words_len]);
        }
        res
    } else {
        let Ok(res) = call_large_proc_words(ctx, host, fast_op, callee, eff_arg_len, ret_words_len) else {
            return Some(super::FAULT_TRAP as u8);
        };
        res
    };
    match words_res {
        Ok(crate::owned_async::ProcWordsOutcome::Ready { force_safepoint }) => {
            if force_safepoint {
                if ctx.stackless_proc_mode {
                    if ctx.quantum_limit != u64::MAX {
                        ctx.quantum_limit = 1;
                    }
                } else {
                    let consumed =
                        (ctx.slice_granted as i128 - ctx.slice_fuel as i128).max(0) as u64;
                    ctx.slice_granted = 0;
                    ctx.slice_fuel = 0;
                    ctx.fuel_used = ctx.fuel_used.saturating_add(consumed);
                    if ctx.quantum_limit != u64::MAX {
                        ctx.quantum_limit = ctx.fuel_used;
                    }
                    let control = super::jit_safepoint(ctx);
                    if control != 0 {
                        return Some(control);
                    }
                }
            }
            Some(0)
        }
        Ok(crate::owned_async::ProcWordsOutcome::Parked { ticket }) => {
            if ctx.stackless_proc_mode {
                return Some(super::STATUS_PROC_PARKED);
            }
            let status = match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitProc {
                    ticket,
                    result_shape: None,
                    request: None,
                },
            ) {
                Ok(super::fiber::FiberIoReply::InlineWords { len, words }) => {
                    let n = len as usize;
                    if n != ret_words_len || n > ctx.ret_slots.len() {
                        return Some(FAULT_INVALID_VALUE as u8);
                    }
                    ctx.ret_slots[..n].copy_from_slice(&words[..n]);
                    0
                }
                Ok(reply) => {
                    if matches!(reply, super::fiber::FiberIoReply::None) && call.result.is_none() {
                        0
                    } else if let (Some(shape), Some(val)) = (call.result.as_ref(), reply.into_fallback_value()) {
                        finish_generic_value_reply(ctx, shape, val)
                    } else {
                        FAULT_INVALID_VALUE as u8
                    }
                }
                Err(code) => code,
            };
            Some(status)
        }
        Ok(crate::owned_async::ProcWordsOutcome::UseValuePath) => None,
        Err(fault) => Some(map_direct_io_fault(ctx, fault)),
    }
}

fn fast_direct_proc_value_fallback(
    ctx: &mut JitContext<'_>,
    call: &Call,
    callee: &str,
    ret_words_len: usize,
    result_arc: &Option<Arc<ValueShape>>,
) -> u8 {
    ctx.sync_text_fast();
    super::vec::sync_all_vec_lens(ctx);
    super::binary::sync_all_binary_lens(ctx);
    if ctx.table_point_host.is_none() {
        return FAULT_HOST_CALL as u8;
    }
    const EMPTY_VAL: super::Value = super::Value::None;
    let mut stack_args = [EMPTY_VAL; 4];
    let mut heap_args = Vec::new();
    let argc = call.arguments.len();
    if argc <= stack_args.len() {
        for (i, (shape, range)) in call.arguments.iter().enumerate() {
            let Some((val, _)) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]) else {
                super::binary::refresh_shared_write_caps(ctx);
                return FAULT_INVALID_VALUE as u8;
            };
            stack_args[i] = val;
        }
    } else {
        heap_args.reserve(argc);
        for (shape, range) in &call.arguments {
            let Some((val, _)) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]) else {
                super::binary::refresh_shared_write_caps(ctx);
                return FAULT_INVALID_VALUE as u8;
            };
            heap_args.push(val);
        }
    }
    super::binary::refresh_shared_write_caps(ctx);
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let args_slice: &mut [super::Value] = if argc <= stack_args.len() {
        &mut stack_args[..argc]
    } else {
        heap_args.as_mut_slice()
    };
    let inv = if ctx.stackless_proc_mode { ctx.io_invocation.max(1) } else { ctx.io_invocation };
    let mut ord = ctx.io_ordinal;
    let ver = ctx.io_version;
    let rel = ctx.io_release;
    let mut alloc_ticket2 = || -> Option<crate::owned_async::AwaitTicket> {
        if inv == 0 {
            return None;
        }
        ord = ord.checked_add(1)?;
        Some(crate::owned_async::AwaitTicket {
            invocation: inv,
            ordinal: ord,
            version: ver,
            release: rel,
        })
    };
    let val_res = host.proc_op_inline(callee, args_slice, call.result.as_ref(), &mut alloc_ticket2);
    ctx.io_ordinal = ord;
    match val_res {
        Ok(crate::owned_async::ProcInlineOutcome::Ready(reply)) => match (&call.result, reply) {
            (None, None) => 0,
            (Some(shape), Some(val)) => finish_generic_value_reply(ctx, shape, val),
            _ => FAULT_HOST_CALL as u8,
        },
        Ok(crate::owned_async::ProcInlineOutcome::Parked { ticket }) => {
            if ctx.stackless_proc_mode {
                return super::STATUS_PROC_PARKED;
            }
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitProc {
                    ticket,
                    result_shape: None,
                    request: None,
                },
            ) {
                Ok(super::fiber::FiberIoReply::InlineWords { len, words }) => {
                    let n = len as usize;
                    if n != ret_words_len || n > ctx.ret_slots.len() {
                        return FAULT_INVALID_VALUE as u8;
                    }
                    ctx.ret_slots[..n].copy_from_slice(&words[..n]);
                    0
                }
                Ok(super::fiber::FiberIoReply::HostPayload(val)) => {
                    let Some(shape) = call.result.as_ref() else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    finish_generic_value_reply(ctx, shape, val)
                }
                Ok(super::fiber::FiberIoReply::None) if call.result.is_none() => 0,
                Ok(_) => FAULT_INVALID_VALUE as u8,
                Err(code) => code,
            }
        }
        Ok(crate::owned_async::ProcInlineOutcome::Fallback { ticket }) => {
            let result_shape = result_arc.clone();
            let req_args = if argc <= stack_args.len() {
                stack_args.into_iter().take(argc).collect()
            } else {
                heap_args
            };
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitProc {
                    ticket,
                    result_shape,
                    request: Some((callee.to_owned(), req_args)),
                },
            ) {
                Ok(super::fiber::FiberIoReply::InlineWords { len, words }) => {
                    let n = len as usize;
                    if n != ret_words_len || n > ctx.ret_slots.len() {
                        return FAULT_INVALID_VALUE as u8;
                    }
                    ctx.ret_slots[..n].copy_from_slice(&words[..n]);
                    0
                }
                Ok(super::fiber::FiberIoReply::HostPayload(val)) => {
                    let Some(shape) = call.result.as_ref() else {
                        return FAULT_INVALID_VALUE as u8;
                    };
                    finish_generic_value_reply(ctx, shape, val)
                }
                Ok(super::fiber::FiberIoReply::None) if call.result.is_none() => 0,
                Ok(_) => FAULT_INVALID_VALUE as u8,
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

#[inline]
fn decode_protocol_binary_vec(
    ctx: &mut JitContext<'_>,
    v_idx: usize,
) -> Option<celc_mir::sum_layout::Value> {
    super::vec::sync_vec_len(ctx, v_idx);
    if ctx.fault != super::FAULT_NONE {
        return None;
    }
    let vlen = ctx.vecs.get(v_idx)?.len();
    let elem_slots = ctx.vecs.get(v_idx)?.elem_slots;
    if elem_slots != 1 {
        return None;
    }
    let mut handles_stack = [0u64; 32];
    let mut handles_heap = Vec::new();
    {
        let slice = ctx.vecs.get(v_idx)?.data.as_slice().get(..vlen)?;
        if vlen <= 32 {
            handles_stack[..vlen].copy_from_slice(slice);
        } else {
            handles_heap.extend_from_slice(slice);
        }
    }
    let handles = if vlen <= 32 {
        &handles_stack[..vlen]
    } else {
        handles_heap.as_slice()
    };
    let mut out = Vec::with_capacity(vlen);
    for &bh in handles {
        let b_idx = bh as usize;
        if b_idx >= ctx.binaries.len() {
            return None;
        }
        out.push(celc_mir::sum_layout::Value::Bytes(
            super::binary::export_shared_bytes(ctx, b_idx),
        ));
    }
    Some(celc_mir::sum_layout::Value::Vector {
        capacity: vlen,
        elements: out.into(),
    })
}

#[inline]
fn decode_protocol_text(ctx: &mut JitContext<'_>, th: u64) -> Option<celc_mir::sum_layout::Value> {
    if ctx.text_fast_handle == th {
        ctx.sync_text_fast();
    }
    let s = super::text::resolve_str(ctx, th)?;
    Some(celc_mir::sum_layout::Value::Text(s.to_owned()))
}

#[inline]
fn finish_protocol_value_reply(
    ctx: &mut JitContext<'_>,
    shape: &ValueShape,
    val: super::Value,
) -> u8 {
    match val {
        super::Value::Ok(inner) => match crate::unbox_value(inner) {
            super::Value::U64(v) => {
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = v;
                0
            }
            super::Value::Bool(b) => {
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = u64::from(b);
                0
            }
            super::Value::Vector { elements, capacity } => {
                if elements.iter().all(|e| matches!(e, super::Value::Bytes(_))) {
                    finish_value_vector_binaries(ctx, elements).unwrap()
                } else {
                    finish_generic_value_reply(
                        ctx,
                        shape,
                        super::Value::Ok(Box::new(super::Value::Vector { elements, capacity })),
                    )
                }
            }
            other => finish_generic_value_reply(ctx, shape, super::Value::Ok(Box::new(other))),
        },
        super::Value::Err(inner) => match crate::unbox_value(inner) {
            super::Value::Text(msg) => {
                if !super::map::check_mem(ctx, msg.capacity()) {
                    return FAULT_MEMORY as u8;
                }
                ctx.ret_slots[0] = 1;
                ctx.ret_slots[1] = ctx.texts.len() as u64;
                ctx.texts.push(msg);
                0
            }
            other => finish_generic_value_reply(ctx, shape, super::Value::Err(Box::new(other))),
        },
        other => finish_generic_value_reply(ctx, shape, other),
    }
}

fn fast_direct_protocol(ctx: &mut JitContext<'_>, call: &Call, callee: &'static str) -> u8 {
    use celc_async_mir::builtins;
    use celc_mir::sum_layout::Value;
    if ctx.table_point_host.is_none() {
        ctx.codec_error = Some("direct protocol host not attached".into());
        return FAULT_HOST_CALL as u8;
    }
    let Some(result_shape_ref) = call.result.as_ref() else {
        return FAULT_INVALID_VALUE as u8;
    };
    ctx.slice_fuel -= 1;
    const EMPTY_ARG: Value = Value::Bool(false);
    let mut stack_args = [EMPTY_ARG; 6];
    let mut heap_args = Vec::new();
    let argc = call.arguments.len();
    let fast_decoded = match callee {
        builtins::HTTP2_ACCEPT_REQUEST
        | builtins::HTTP3_ACCEPT_REQUEST
        | builtins::HTTP2_READ_REQUEST
        | builtins::HTTP3_READ_REQUEST
            if argc == 1 =>
        {
            stack_args[0] = Value::U64(ctx.arg_slots[0]);
            true
        }
        builtins::HTTP2_ACCEPT_REQUEST_TIMEOUT
        | builtins::HTTP3_ACCEPT_REQUEST_TIMEOUT
        | builtins::HTTP2_READ_REQUEST_TIMEOUT
        | builtins::HTTP3_READ_REQUEST_TIMEOUT
            if argc == 2 =>
        {
            stack_args[0] = Value::U64(ctx.arg_slots[0]);
            stack_args[1] = Value::U64(ctx.arg_slots[1]);
            true
        }
        builtins::HTTP2_RESPOND
        | builtins::HTTP3_RESPOND
        | builtins::HTTP2_RESPOND_TIMEOUT
        | builtins::HTTP3_RESPOND_TIMEOUT
            if argc == 4 || argc == 5 =>
        {
            let Some(hdrs) = decode_protocol_binary_vec(ctx, ctx.arg_slots[2] as usize) else {
                return if ctx.fault != super::FAULT_NONE { ctx.fault as u8 } else { FAULT_INVALID_VALUE as u8 };
            };
            let b_idx = ctx.arg_slots[3] as usize;
            if b_idx >= ctx.binaries.len() {
                return FAULT_INVALID_VALUE as u8;
            }
            let body = Value::Bytes(super::binary::export_shared_bytes(ctx, b_idx));
            stack_args[0] = Value::U64(ctx.arg_slots[0]);
            stack_args[1] = Value::U64(ctx.arg_slots[1]);
            stack_args[2] = hdrs;
            stack_args[3] = body;
            if argc == 5 {
                stack_args[4] = Value::U64(ctx.arg_slots[4]);
            }
            true
        }
        builtins::HTTP2_REQUEST
        | builtins::HTTP3_REQUEST
        | builtins::HTTP2_REQUEST_TIMEOUT
        | builtins::HTTP3_REQUEST_TIMEOUT
            if argc == 5 || argc == 6 =>
        {
            let Some(method) = decode_protocol_text(ctx, ctx.arg_slots[1]) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let Some(uri) = decode_protocol_text(ctx, ctx.arg_slots[2]) else {
                return FAULT_INVALID_VALUE as u8;
            };
            let Some(hdrs) = decode_protocol_binary_vec(ctx, ctx.arg_slots[3] as usize) else {
                return if ctx.fault != super::FAULT_NONE { ctx.fault as u8 } else { FAULT_INVALID_VALUE as u8 };
            };
            let b_idx = ctx.arg_slots[4] as usize;
            if b_idx >= ctx.binaries.len() {
                return FAULT_INVALID_VALUE as u8;
            }
            let body = Value::Bytes(super::binary::export_shared_bytes(ctx, b_idx));
            stack_args[0] = Value::U64(ctx.arg_slots[0]);
            stack_args[1] = method;
            stack_args[2] = uri;
            stack_args[3] = hdrs;
            stack_args[4] = body;
            if argc == 6 {
                stack_args[5] = Value::U64(ctx.arg_slots[5]);
            }
            true
        }
        _ => false,
    };
    if !fast_decoded {
        ctx.sync_text_fast();
        super::vec::sync_all_vec_lens(ctx);
        super::binary::sync_all_binary_lens(ctx);
        if argc <= stack_args.len() {
            for (i, (shape, range)) in call.arguments.iter().enumerate() {
                let Some((value, _)) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]) else {
                    super::binary::refresh_shared_write_caps(ctx);
                    return FAULT_INVALID_VALUE as u8;
                };
                stack_args[i] = value;
            }
        } else {
            heap_args.reserve(argc);
            for (shape, range) in &call.arguments {
                let Some((value, _)) = decode_entry_value(ctx, shape, &ctx.arg_slots[range.clone()]) else {
                    super::binary::refresh_shared_write_caps(ctx);
                    return FAULT_INVALID_VALUE as u8;
                };
                heap_args.push(value);
            }
        }
        super::binary::refresh_shared_write_caps(ctx);
    }
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct protocol host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let args_slice: &[Value] = if argc <= stack_args.len() {
        &stack_args[..argc]
    } else {
        heap_args.as_slice()
    };
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    let deadline = ctx.has_deadline.then_some(ctx.deadline);
    match host.protocol_inline_or_park(callee, args_slice, Some(result_shape_ref), ticket, deadline) {
        Ok(crate::owned_async::ProtocolDirectOutcome::Ready(val)) => {
            finish_protocol_value_reply(ctx, result_shape_ref, val)
        }
        Ok(crate::owned_async::ProtocolDirectOutcome::Parked) => {
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitDirectTcp { ticket, is_read: true },
            ) {
                Ok(super::fiber::FiberIoReply::HostPayload(val)) => {
                    finish_protocol_value_reply(ctx, result_shape_ref, val)
                }
                Ok(_) => FAULT_INVALID_VALUE as u8,
                Err(code) => code,
            }
        }
        Ok(crate::owned_async::ProtocolDirectOutcome::Fallback) => {
            let result_shape = Arc::new(result_shape_ref.clone());
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee,
                    args: if argc <= stack_args.len() {
                        stack_args.into_iter().take(argc).collect()
                    } else {
                        heap_args
                    },
                    result_shape,
                    partial_write: None,
                },
            ) {
                Ok(super::fiber::FiberIoReply::HostPayload(val)) => {
                    finish_protocol_value_reply(ctx, result_shape_ref, val)
                }
                Ok(_) => FAULT_INVALID_VALUE as u8,
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

fn fast_direct_tcp_write(ctx: &mut JitContext<'_>) -> u8 {
    let Some(host) = ctx.table_point_host else {
        ctx.codec_error = Some("direct tcp host not attached".into());
        return FAULT_HOST_CALL as u8;
    };
    let handle = ctx.arg_slots[0];
    let bin_handle = ctx.arg_slots[1] as usize;
    ctx.slice_fuel -= 1;
    let Some(ticket) = next_io_ticket(ctx) else {
        ctx.codec_error = Some("await ticket exhausted".into());
        return FAULT_HOST_CALL as u8;
    };
    super::binary::sync_binary_len(ctx, bin_handle);
    let Some(bin) = ctx.binaries.get(bin_handle) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let deadline = ctx.has_deadline.then_some(ctx.deadline);
    let outcome = host.tcp_write_slice_or_arm_inline(handle, bin.as_slice(), ticket, deadline);
    match outcome {
        Ok(crate::owned_async::TcpWriteInlineOutcome::Immediate(written)) => {
            finish_result_u64(ctx, Ok(written))
        }
        Ok(crate::owned_async::TcpWriteInlineOutcome::Armed) => {
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::AwaitDirectTcp { ticket, is_read: false },
            ) {
                Ok(reply) => finish_tcp_write_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Ok(crate::owned_async::TcpWriteInlineOutcome::Fallback(partial)) => {
            let shared_bytes = super::binary::export_shared_bytes(ctx, bin_handle);
            let result_shape = Arc::new(ValueShape::Result(
                Box::new(ValueShape::U64),
                Box::new(ValueShape::HeapText),
            ));
            match super::fiber::suspend_for_io(
                ctx,
                super::fiber::FiberYieldKind::FallbackAwait {
                    ticket,
                    callee: celc_async_mir::builtins::TCP_WRITE,
                    args: vec![super::Value::U64(handle), super::Value::Bytes(shared_bytes)],
                    result_shape,
                    partial_write: partial,
                },
            ) {
                Ok(reply) => finish_tcp_write_reply(ctx, reply),
                Err(code) => code,
            }
        }
        Err(fault) => map_direct_io_fault(ctx, fault),
    }
}

pub(super) extern "C" fn invoke(raw: *mut JitContext, index: u32) -> u8 {
    let ctx = unsafe { &mut *raw };
    // The executing CompiledProgram pins the immutable call signatures.
    let calls = unsafe { &*ctx.host_calls };
    let Some(call) = calls.get(index as usize) else { return FAULT_INVALID_VALUE as u8 };
    // Zero-allocation fast path for pre-encoded Copy ConstTable lookups.
    if let Target::FlatConstTable(ref flat) = call.target {
        ctx.slice_fuel -= 1;
        if ctx.slice_fuel <= 0 {
            let control = super::jit_safepoint(ctx);
            if control != 0 {
                return control;
            }
        }
        let Some(&word) = ctx.arg_slots.first() else {
            return FAULT_INVALID_VALUE as u8;
        };
        let Some(src) = flat.lookup(word) else {
            return super::FAULT_TRAP as u8;
        };
        let Some(dst) = ctx.ret_slots.get_mut(..flat.width) else {
            return FAULT_INVALID_VALUE as u8;
        };
        dst.copy_from_slice(src);
        return 0;
    }
    // Zero-allocation fast path for C1M word-level process operations
    // (`host.proc_op_words_inline` is wrapped in `catch_unwind` before any `suspend_for_io` yield).
    if let Target::DirectProc {
        ref callee,
        fast_op,
        arg_words_len,
        ret_words_len,
        ref spawn_variant_words,
        ..
    } = call.target
    {
        if let Some(status) = try_fast_direct_proc_words(
            ctx,
            call,
            fast_op,
            callee,
            arg_words_len,
            ret_words_len,
            spawn_variant_words.as_deref(),
        ) {
            return status;
        }
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Target::DirectSend { .. } = &call.target {
            let res = execute(ctx, call);
            super::binary::refresh_shared_write_caps(ctx);
            return res.err().unwrap_or(0);
        }
        if let Target::DirectTcpRead { reuse_slot } = call.target {
            return fast_direct_tcp_read(ctx, reuse_slot);
        }
        if matches!(call.target, Target::DirectTcpWrite) {
            return fast_direct_tcp_write(ctx);
        }
        if matches!(call.target, Target::DirectTcpClose) {
            return fast_direct_tcp_close(ctx);
        }
        if matches!(call.target, Target::DirectTcpSetNodelay) {
            return fast_direct_tcp_set_nodelay(ctx);
        }
        if matches!(call.target, Target::DirectTcpConnect) {
            return fast_direct_tcp_connect(ctx);
        }
        if matches!(call.target, Target::DirectDnsResolve) {
            return fast_direct_dns_resolve(ctx);
        }
        if matches!(call.target, Target::DirectStoreGet) {
            return fast_direct_store_get(ctx);
        }
        if matches!(call.target, Target::DirectStoreRead) {
            return fast_direct_store_read(ctx);
        }
        if matches!(call.target, Target::DirectStorePut) {
            return fast_direct_store_put(ctx);
        }
        if matches!(call.target, Target::DirectStoreAppend) {
            return fast_direct_store_append(ctx);
        }
        if matches!(call.target, Target::DirectStoreRemove) {
            return fast_direct_store_remove(ctx);
        }
        if matches!(call.target, Target::DirectUdpSend) {
            return fast_direct_udp_send(ctx);
        }
        if matches!(call.target, Target::DirectUdpRecv) {
            return fast_direct_udp_recv(ctx);
        }
        if matches!(call.target, Target::DirectWsSend) {
            return fast_direct_ws_send(ctx);
        }
        if matches!(call.target, Target::DirectWsRecv) {
            return fast_direct_ws_recv(ctx);
        }
        if let Target::DirectProc {
            ref callee,
            ret_words_len,
            ref result_arc,
            ..
        } = call.target
        {
            return fast_direct_proc_value_fallback(
                ctx,
                call,
                callee,
                ret_words_len,
                result_arc,
            );
        }
        if matches!(call.target, Target::DirectSleepMs) {
            return fast_direct_sleep_ms(ctx);
        }
        if let Target::DirectProtocol { callee } = call.target {
            return fast_direct_protocol(ctx, call, callee);
        }
        if let Target::TablePoint { fast, .. } = call.target {
            if let Some(status) = try_fast_table_point(ctx, call, fast) {
                return status;
            }
        }
        let res = execute(ctx, call);
        ctx.sync_pdict_fast_ptr();
        super::binary::refresh_shared_write_caps(ctx);
        res.err().unwrap_or(0)
    })) {
        Ok(status) => status,
        Err(_) => super::FAULT_TRAP as u8,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DirectTableOp {
    PdictGet,
    PdictPut,
    PdictErase,
    PtermGet,
    PtermPut,
    PtermErase,
    TableGet { ordered: bool },
    TablePut { ordered: bool, if_absent: bool },
    TableRemove { ordered: bool },
    OrderedFirst,
    OrderedLast,
    OrderedNext,
    OrderedPrev,
    AtomicLoadU64,
    AtomicStoreU64,
    AtomicFetchAddU64,
    AtomicArrayLoadU64,
    AtomicArrayStoreU64,
    AtomicArrayFetchAddU64,
    EtsInsertU64_4,
    EtsLookupElementU64,
    EtsUpdateCounterU64,
    EtsUpdateElementU64,
    EtsMemberU64,
    EtsDeleteU64,
    CacheGet,
    CachePut { with_ttl: bool },
    CacheKeyOp { op: u8 },
    BagKvOp { duplicate: bool, op: u8 },
    ZSetScoreOp { incr: bool },
    ZSetMemberOp { op: u8 },
}

pub(super) fn fast_table_borrowed_bin_args(callee: &str) -> Option<&'static [usize]> {
    let fast = FastTableOp::classify(callee);
    match fast {
        FastTableOp::OrderedRange | FastTableOp::TablePut { .. } => Some(&[1, 2]),
        FastTableOp::TableGet { .. }
        | FastTableOp::TableRemove { .. }
        | FastTableOp::OrderedNext
        | FastTableOp::OrderedPrev
        | FastTableOp::OrderedPrefix
        | FastTableOp::CacheGet
        | FastTableOp::CacheRemove
        | FastTableOp::CacheTtl
        | FastTableOp::CacheTouch
        | FastTableOp::BagCount { .. }
        | FastTableOp::BagDeleteKey { .. }
        | FastTableOp::BagLookup { .. }
        | FastTableOp::ZSetZadd
        | FastTableOp::ZSetZincrby
        | FastTableOp::ZSetZscore
        | FastTableOp::ZSetZrem
        | FastTableOp::ZSetZrank { .. } => Some(&[1]),
        FastTableOp::CachePut
        | FastTableOp::CachePutEx
        | FastTableOp::BagInsert { .. }
        | FastTableOp::BagContains { .. }
        | FastTableOp::BagDeleteObject { .. } => Some(&[1, 2]),
        _ => None,
    }
}

pub(super) fn direct_table_op(name: &str) -> Option<DirectTableOp> {
    let callee = celc_async_mir::owned::table_point_callee(name)?;
    Some(match callee {
        "std::process_dict::get" => DirectTableOp::PdictGet,
        "std::process_dict::put" => DirectTableOp::PdictPut,
        "std::process_dict::erase" => DirectTableOp::PdictErase,
        "std::persistent_term::get" => DirectTableOp::PtermGet,
        "std::persistent_term::put" => DirectTableOp::PtermPut,
        "std::persistent_term::erase" => DirectTableOp::PtermErase,
        "std::table::get" => DirectTableOp::TableGet { ordered: false },
        "std::ordered_set_table::get" => DirectTableOp::TableGet { ordered: true },
        "std::table::put" => DirectTableOp::TablePut { ordered: false, if_absent: false },
        "std::table::put_if_absent" => DirectTableOp::TablePut { ordered: false, if_absent: true },
        "std::ordered_set_table::put" => DirectTableOp::TablePut { ordered: true, if_absent: false },
        "std::ordered_set_table::put_if_absent" => DirectTableOp::TablePut { ordered: true, if_absent: true },
        "std::table::remove" => DirectTableOp::TableRemove { ordered: false },
        "std::ordered_set_table::remove" => DirectTableOp::TableRemove { ordered: true },
        "std::ordered_set_table::first" => DirectTableOp::OrderedFirst,
        "std::ordered_set_table::last" => DirectTableOp::OrderedLast,
        "std::ordered_set_table::next" => DirectTableOp::OrderedNext,
        "std::ordered_set_table::prev" => DirectTableOp::OrderedPrev,
        "std::atomic::load_u64" => DirectTableOp::AtomicLoadU64,
        "std::atomic::store_u64" => DirectTableOp::AtomicStoreU64,
        "std::atomic::fetch_add_u64" => DirectTableOp::AtomicFetchAddU64,
        "std::atomic::array_load_u64" => DirectTableOp::AtomicArrayLoadU64,
        "std::atomic::array_store_u64" => DirectTableOp::AtomicArrayStoreU64,
        "std::atomic::array_fetch_add_u64" => DirectTableOp::AtomicArrayFetchAddU64,
        "std::ets::insert_u64_4" => DirectTableOp::EtsInsertU64_4,
        "std::ets::lookup_element_u64" => DirectTableOp::EtsLookupElementU64,
        "std::ets::update_counter_u64" => DirectTableOp::EtsUpdateCounterU64,
        "std::ets::update_element_u64" => DirectTableOp::EtsUpdateElementU64,
        "std::ets::member_u64" => DirectTableOp::EtsMemberU64,
        "std::ets::delete_u64" => DirectTableOp::EtsDeleteU64,
        "std::cache_table::get" => DirectTableOp::CacheGet,
        "std::cache_table::put" => DirectTableOp::CachePut { with_ttl: false },
        "std::cache_table::put_ex" => DirectTableOp::CachePut { with_ttl: true },
        "std::cache_table::remove" => DirectTableOp::CacheKeyOp { op: 0 },
        "std::cache_table::touch" => DirectTableOp::CacheKeyOp { op: 1 },
        "std::cache_table::ttl" => DirectTableOp::CacheKeyOp { op: 2 },
        "std::bag_table::insert" => DirectTableOp::BagKvOp { duplicate: false, op: 0 },
        "std::bag_table::contains" => DirectTableOp::BagKvOp { duplicate: false, op: 1 },
        "std::bag_table::delete_object" => DirectTableOp::BagKvOp { duplicate: false, op: 2 },
        "std::duplicate_bag_table::insert" => DirectTableOp::BagKvOp { duplicate: true, op: 0 },
        "std::duplicate_bag_table::contains" => DirectTableOp::BagKvOp { duplicate: true, op: 1 },
        "std::duplicate_bag_table::delete_object" => DirectTableOp::BagKvOp { duplicate: true, op: 2 },
        "std::zset_table::zadd" => DirectTableOp::ZSetScoreOp { incr: false },
        "std::zset_table::zincrby" => DirectTableOp::ZSetScoreOp { incr: true },
        "std::zset_table::zrank" => DirectTableOp::ZSetMemberOp { op: 0 },
        "std::zset_table::zrevrank" => DirectTableOp::ZSetMemberOp { op: 1 },
        "std::zset_table::zrem" => DirectTableOp::ZSetMemberOp { op: 2 },
        "std::zset_table::zscore" => DirectTableOp::ZSetMemberOp { op: 3 },
        _ => return None,
    })
}

#[cold]
#[inline(never)]
fn write_err_unmetered(ctx: &mut JitContext, msg: String) -> u8 {
    if !super::map::check_mem(ctx, msg.capacity()) {
        return FAULT_MEMORY as u8;
    }
    ctx.ret_slots[0] = 1;
    ctx.ret_slots[1] = ctx.texts.len() as u64;
    if ctx.ret_slots.len() > 2 {
        ctx.ret_slots[2..].fill(0);
    }
    ctx.texts.push(msg);
    0
}

#[inline(always)]
fn resolve_table_slot<'a>(
    ctx: &'a mut JitContext,
    reg: &crate::concurrent::Registry,
    id: u64,
) -> Option<&'a crate::concurrent::TableSlot> {
    if ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed()) {
        return ctx.cached_table.as_ref();
    }
    resolve_table_slot_cold(ctx, reg, id)
}

#[cold]
#[inline(never)]
fn resolve_table_slot_cold<'a>(
    ctx: &'a mut JitContext,
    reg: &crate::concurrent::Registry,
    id: u64,
) -> Option<&'a crate::concurrent::TableSlot> {
    ctx.cached_table = reg.clone_table_slot(id);
    ctx.cached_table.as_ref()
}

#[cold]
#[inline(never)]
fn write_closed_handle_err(ctx: &mut JitContext) -> u8 {
    write_err_unmetered(ctx, "closed, foreign or incorrect shared resource handle".into())
}

#[allow(dead_code)]
#[inline(always)]
fn write_result_unit_unmetered(ctx: &mut JitContext, res: Result<(), String>) -> u8 {
    match res {
        Ok(()) => {
            ctx.ret_slots[0] = 0;
            0
        }
        Err(msg) => write_err_unmetered(ctx, msg),
    }
}

#[inline(always)]
fn write_result_u64_unmetered(ctx: &mut JitContext, res: Result<u64, String>) -> u8 {
    match res {
        Ok(val) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = val;
            0
        }
        Err(msg) => write_err_unmetered(ctx, msg),
    }
}

#[inline(always)]
fn write_result_opt_small_bytes_unmetered(
    ctx: &mut JitContext,
    res: Result<Option<cel_table::SmallBytes>, String>,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::MAX;
            0
        }
        Ok(Some(bytes)) => {
            let len = bytes.len();
            if len > super::binary::INLINE_BIN_CAP && !super::map::check_mem(ctx, len) {
                return FAULT_MEMORY as u8;
            }
            let Some(handle) = super::binary::push_small_bytes(ctx, bytes) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = handle;
            0
        }
        Err(msg) => write_err_unmetered(ctx, msg),
    }
}

#[inline]
fn write_result_opt_pair_unmetered(
    ctx: &mut JitContext,
    res: Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String>,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
        }
        Ok(Some((key, val))) => {
            let ks = key;
            let vs = val;
            let extra = (if ks.len() > super::binary::INLINE_BIN_CAP { ks.len() } else { 0 })
                + (if vs.len() > super::binary::INLINE_BIN_CAP { vs.len() } else { 0 });
            if extra > 0 && !super::map::check_mem(ctx, extra) {
                return FAULT_MEMORY as u8;
            }
            let Some(kh) = super::binary::push_small_bytes(ctx, ks) else {
                return FAULT_MEMORY as u8;
            };
            let Some(vh) = super::binary::push_small_bytes(ctx, vs) else {
                return FAULT_MEMORY as u8;
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 1;
            ctx.ret_slots[2] = kh;
            ctx.ret_slots[3] = vh;
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
            ctx.texts.push(msg);
        }
    }
    0
}

#[inline]
unsafe fn raw_bytes<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        Some(&[])
    } else if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(ptr, len) })
    }
}

pub(super) extern "C" fn jit_pdict_get_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let res = {
        let ctx_ro = unsafe { &*raw };
        if let Some(cell) = ctx_ro.pdict_cell {
            let Ok(dict_ref) = cell.try_borrow() else { return FAULT_HOST_CALL as u8; };
            Ok(dict_ref.as_deref().and_then(|d| d.get_bytes(key)))
        } else {
            let Some(host) = ctx_ro.table_point_host else {
                return FAULT_HOST_CALL as u8;
            };
            let Some(r) = host.pdict_get_raw(key) else {
                return FAULT_HOST_CALL as u8;
            };
            r
        }
    };
    let ctx = unsafe { &mut *raw };
    write_result_opt_small_bytes_unmetered(ctx, res)
}

#[cold]
#[inline(never)]
fn jit_pdict_put_slow(raw: *mut JitContext, key: &[u8], val: &[u8], discard_ok: u8) -> u8 {
    if discard_ok != 0 {
        let res = {
            let ctx_ro = unsafe { &*raw };
            let Some(host) = ctx_ro.table_point_host else {
                return FAULT_HOST_CALL as u8;
            };
            let Some(r) = host.pdict_put_raw(key, val) else {
                return FAULT_HOST_CALL as u8;
            };
            r.map(|_| ())
        };
        let ctx = unsafe { &mut *raw };
        return match res {
            Ok(()) => {
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = u64::MAX;
                0
            }
            Err(msg) => write_err_unmetered(ctx, msg),
        };
    }
    let res = {
        let ctx_ro = unsafe { &*raw };
        if let Some(cell) = ctx_ro.pdict_cell {
            let Ok(mut guard) = cell.try_borrow_mut() else { return FAULT_HOST_CALL as u8; };
            let r = crate::process_dict::put_raw(&mut guard, key, val);
            unsafe { &mut *raw }.set_pdict_fast(guard.as_deref_mut());
            r
        } else {
            let Some(host) = ctx_ro.table_point_host else {
                return FAULT_HOST_CALL as u8;
            };
            let Some(r) = host.pdict_put_raw(key, val) else {
                return FAULT_HOST_CALL as u8;
            };
            r
        }
    };
    let ctx = unsafe { &mut *raw };
    write_result_opt_small_bytes_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_pdict_put_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
    vptr: *const u8,
    vlen: usize,
    discard_ok: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let Some(val) = (unsafe { raw_bytes(vptr, vlen) }) else { return FAULT_INVALID_VALUE as u8; };
    if discard_ok != 0 {
        let cell = unsafe { (*raw).pdict_cell };
        if let Some(cell) = cell {
            let Ok(mut guard) = cell.try_borrow_mut() else { return FAULT_HOST_CALL as u8; };
            crate::process_dict::put_raw_discard(&mut guard, key, val);
            let ctx = unsafe { &mut *raw };
            ctx.set_pdict_fast(guard.as_deref_mut());
            drop(guard);
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::MAX;
            return 0;
        }
    }
    jit_pdict_put_slow(raw, key, val, discard_ok)
}

#[cold]
#[inline(never)]
fn jit_pdict_erase_slow(raw: *mut JitContext, key: &[u8], discard_ok: u8) -> u8 {
    if discard_ok != 0 {
        let res = {
            let ctx_ro = unsafe { &*raw };
            let Some(host) = ctx_ro.table_point_host else {
                return FAULT_HOST_CALL as u8;
            };
            let Some(r) = host.pdict_erase_raw(key) else {
                return FAULT_HOST_CALL as u8;
            };
            r.map(|_| ())
        };
        let ctx = unsafe { &mut *raw };
        return match res {
            Ok(()) => {
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = u64::MAX;
                0
            }
            Err(msg) => write_err_unmetered(ctx, msg),
        };
    }
    let res = {
        let ctx_ro = unsafe { &*raw };
        if let Some(cell) = ctx_ro.pdict_cell {
            let Ok(mut guard) = cell.try_borrow_mut() else { return FAULT_HOST_CALL as u8; };
            let r = crate::process_dict::erase_raw(&mut guard, key);
            unsafe { &mut *raw }.set_pdict_fast(guard.as_deref_mut());
            r
        } else {
            let Some(host) = ctx_ro.table_point_host else {
                return FAULT_HOST_CALL as u8;
            };
            let Some(r) = host.pdict_erase_raw(key) else {
                return FAULT_HOST_CALL as u8;
            };
            r
        }
    };
    let ctx = unsafe { &mut *raw };
    write_result_opt_small_bytes_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_pdict_erase_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
    discard_ok: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    if discard_ok != 0 {
        let cell = unsafe { (*raw).pdict_cell };
        if let Some(cell) = cell {
            let Ok(mut guard) = cell.try_borrow_mut() else { return FAULT_HOST_CALL as u8; };
            crate::process_dict::erase_raw_discard(&mut guard, key);
            let ctx = unsafe { &mut *raw };
            ctx.set_pdict_fast(guard.as_deref_mut());
            drop(guard);
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::MAX;
            return 0;
        }
    }
    jit_pdict_erase_slow(raw, key, discard_ok)
}

#[cold]
#[inline(never)]
fn jit_table_get_host_slow(
    ctx: &mut JitContext,
    id: u64,
    key: &[u8],
    ordered: bool,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(r) = host.table_get_raw(ordered, id, key) else {
        return FAULT_HOST_CALL as u8;
    };
    write_result_opt_small_bytes_unmetered(ctx, r)
}

pub(super) extern "C" fn jit_table_get_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    ordered: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ordered = ordered != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_table_get_host_slow(ctx, id, key, ordered);
    };
    let res = if let Some(slot) = ctx.cached_table.as_ref().filter(|s| s.id == id && !s.is_closed()) {
        crate::concurrent::Registry::table_get_on_slot(slot, owner, ordered, key)
    } else if ctx.cached_table_id != id {
        ctx.cached_table_id = id;
        let Some(r) = reg.with_table_slot(id, |slot| {
            crate::concurrent::Registry::table_get_on_slot(slot, owner, ordered, key)
        }) else {
            return write_closed_handle_err(ctx);
        };
        r
    } else {
        let Some(slot) = resolve_table_slot_cold(ctx, reg, id) else {
            return write_closed_handle_err(ctx);
        };
        crate::concurrent::Registry::table_get_on_slot(slot, owner, ordered, key)
    };
    write_result_opt_small_bytes_unmetered(ctx, res)
}

#[cold]
#[inline(never)]
fn jit_table_put_host_slow(
    ctx: &mut JitContext,
    id: u64,
    key: &[u8],
    val: &[u8],
    ordered: bool,
    if_absent: bool,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(r) = host.table_put_raw(ordered, id, key, val, if_absent) else {
        return FAULT_HOST_CALL as u8;
    };
    write_result_u64_unmetered(ctx, r.map(u64::from))
}

pub(super) extern "C" fn jit_table_put_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    vptr: *const u8,
    vlen: usize,
    flags: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let Some(val) = (unsafe { raw_bytes(vptr, vlen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ordered = (flags & 1) != 0;
    let if_absent = (flags & 2) != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_table_put_host_slow(ctx, id, key, val, ordered, if_absent);
    };
    let res = if let Some(slot) = ctx.cached_table.as_ref().filter(|s| s.id == id && !s.is_closed()) {
        crate::concurrent::Registry::table_put_on_slot(slot, owner, ordered, key, val, if_absent)
    } else if ctx.cached_table_id != id {
        ctx.cached_table_id = id;
        let Some(r) = reg.with_table_slot(id, |slot| {
            crate::concurrent::Registry::table_put_on_slot(slot, owner, ordered, key, val, if_absent)
        }) else {
            return write_closed_handle_err(ctx);
        };
        r
    } else {
        let Some(slot) = resolve_table_slot_cold(ctx, reg, id) else {
            return write_closed_handle_err(ctx);
        };
        crate::concurrent::Registry::table_put_on_slot(slot, owner, ordered, key, val, if_absent)
    }
    .map(u64::from);
    write_result_u64_unmetered(ctx, res)
}

#[cold]
#[inline(never)]
fn jit_table_remove_host_slow(
    ctx: &mut JitContext,
    id: u64,
    key: &[u8],
    ordered: bool,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(r) = host.table_remove_raw(ordered, id, key) else {
        return FAULT_HOST_CALL as u8;
    };
    write_result_u64_unmetered(ctx, r.map(u64::from))
}

pub(super) extern "C" fn jit_table_remove_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    ordered: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ordered = ordered != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_table_remove_host_slow(ctx, id, key, ordered);
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = crate::concurrent::Registry::table_remove_on_slot(slot, owner, ordered, key)
        .map(u64::from);
    write_result_u64_unmetered(ctx, res)
}

#[cold]
#[inline(never)]
fn jit_ordered_next_host_slow(
    ctx: &mut JitContext,
    id: u64,
    key: &[u8],
    is_rev: bool,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(r) = (if is_rev {
        host.ordered_table_prev_raw(id, key)
    } else {
        host.ordered_table_next_raw(id, key)
    }) else {
        return FAULT_HOST_CALL as u8;
    };
    write_result_opt_pair_unmetered(ctx, r)
}

pub(super) extern "C" fn jit_ordered_next_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    reverse: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let is_rev = reverse != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_ordered_next_host_slow(ctx, id, key, is_rev);
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = if is_rev {
        crate::concurrent::Registry::ordered_prev_on_slot(slot, owner, key)
    } else {
        crate::concurrent::Registry::ordered_next_on_slot(slot, owner, key)
    };
    write_result_opt_pair_unmetered(ctx, res)
}

#[inline]
fn write_result_opt_key_u64_unmetered(
    ctx: &mut JitContext,
    res: Result<Option<(cel_table::SmallBytes, u64, u64)>, String>,
    reuse_handle: u64,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
            ctx.wide_tmp[0] = 0;
        }
        Ok(Some((key, len, val))) => {
            let kh = if key.len() <= super::binary::INLINE_BIN_CAP {
                let kslice = key.as_slice();
                if reuse_handle != u64::MAX {
                    if let Some(super::binary::CowBinary::Inline { len: ilen, buf }) =
                        ctx.binaries.get_mut(reuse_handle as usize)
                    {
                        buf.write_at(0, kslice);
                        *ilen = kslice.len() as u8;
                        ctx.binary_headers[reuse_handle as usize].ptr = buf.as_ptr();
                        ctx.binary_headers[reuse_handle as usize].len = kslice.len() as u64;
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = 1;
                        ctx.ret_slots[2] = reuse_handle;
                        ctx.ret_slots[3] = val;
                        ctx.wide_tmp[0] = len;
                        return 0;
                    }
                }
                let need = size_of::<super::vec::VecHeader<u8>>();
                if !super::map::check_mem(ctx, need) {
                    return FAULT_MEMORY as u8;
                }
                if ctx.binaries.len() + 1 > ctx.binaries.capacity()
                    || ctx.binary_headers.len() + 1 > ctx.binary_headers.capacity()
                    || ctx.binary_caps.len() + 1 > ctx.binary_caps.capacity()
                {
                    super::binary::reserve_additional(ctx, 64);
                }
                super::binary::push_slice_prechecked(ctx, kslice)
            } else {
                if !super::map::check_mem(ctx, key.len()) {
                    return FAULT_MEMORY as u8;
                }
                let Some(h) = super::binary::push_small_bytes(ctx, key) else {
                    return FAULT_MEMORY as u8;
                };
                h
            };
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 1;
            ctx.ret_slots[2] = kh;
            ctx.ret_slots[3] = val;
            ctx.wide_tmp[0] = len;
        }
        Err(msg) => {
            ctx.ret_slots[3] = 0;
            ctx.wide_tmp[0] = 0;
            return write_err_unmetered(ctx, msg);
        }
    }
    0
}

#[cold]
#[inline(never)]
fn jit_ordered_first_host_slow(
    ctx: &mut JitContext,
    id: u64,
    is_rev: bool,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(r) = (if is_rev {
        host.ordered_table_last_raw(id)
    } else {
        host.ordered_table_first_raw(id)
    }) else {
        return FAULT_HOST_CALL as u8;
    };
    write_result_opt_pair_unmetered(ctx, r)
}

pub(super) extern "C" fn jit_ordered_first_bytes(
    raw: *mut JitContext,
    id: u64,
    reverse: u8,
) -> u8 {
    let is_rev = reverse != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_ordered_first_host_slow(ctx, id, is_rev);
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = if is_rev {
        crate::concurrent::Registry::ordered_last_on_slot(slot, owner)
    } else {
        crate::concurrent::Registry::ordered_first_on_slot(slot, owner)
    };
    write_result_opt_pair_unmetered(ctx, res)
}

#[cold]
#[inline(never)]
fn jit_ordered_walk_u64_host_slow(
    ctx: &mut JitContext,
    id: u64,
    key: &[u8],
    little: bool,
    is_edge: bool,
    is_rev: bool,
    reuse_handle: u64,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let raw_pair = match (is_edge, is_rev) {
        (true, false) => {
            let Some(r) = host.ordered_table_first_raw(id) else { return FAULT_HOST_CALL as u8; };
            r
        }
        (false, false) => {
            let Some(r) = host.ordered_table_next_raw(id, key) else { return FAULT_HOST_CALL as u8; };
            r
        }
        (true, true) => {
            let Some(r) = host.ordered_table_last_raw(id) else { return FAULT_HOST_CALL as u8; };
            r
        }
        (false, true) => {
            let Some(r) = host.ordered_table_prev_raw(id, key) else { return FAULT_HOST_CALL as u8; };
            r
        }
    };
    let res = raw_pair.map(|opt| opt.map(|(k, v)| {
        let s = v.as_slice();
        let val = if let Ok(arr) = <[u8; 8]>::try_from(s) {
            if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
        } else {
            0
        };
        (k, s.len() as u64, val)
    }));
    write_result_opt_key_u64_unmetered(ctx, res, reuse_handle)
}

/// Fused ordered-table walk helper (`flags & 1 = little`, `flags & 2 = is_edge(first/last)`, `flags & 4 = is_reverse(last/prev)`).
/// Returns `Ok(Some((key_handle, decoded_u64)))` in `ret_slots[0..4]` and actual value length in `wide_tmp[0]`.
pub(super) extern "C" fn jit_ordered_walk_u64_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    flags: u8,
    reuse_handle: u64,
) -> u8 {
    let little = (flags & 1) != 0;
    let is_edge = (flags & 2) != 0;
    let is_rev = (flags & 4) != 0;
    let key = if is_edge {
        &[][..]
    } else {
        let Some(k) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
        k
    };
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_ordered_walk_u64_host_slow(ctx, id, key, little, is_edge, is_rev, reuse_handle);
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        ctx.ret_slots[3] = 0;
        ctx.wide_tmp[0] = 0;
        return write_closed_handle_err(ctx);
    };
    let res = match (is_edge, is_rev) {
        (true, false) => crate::concurrent::Registry::ordered_first_u64_on_slot(slot, owner, little),
        (false, false) => crate::concurrent::Registry::ordered_next_u64_on_slot(slot, owner, key, little),
        (true, true) => crate::concurrent::Registry::ordered_last_u64_on_slot(slot, owner, little),
        (false, true) => crate::concurrent::Registry::ordered_prev_u64_on_slot(slot, owner, key, little),
    };
    write_result_opt_key_u64_unmetered(ctx, res, reuse_handle)
}

pub(super) extern "C" fn jit_atomic_u64(
    raw: *mut JitContext,
    op: u8,
    id: u64,
    arg: u64,
) -> u8 {
    let ctx = unsafe { &mut *raw };
    let reg = match ctx.table_registry.map(|(_, r)| r).or_else(|| ctx.table_point_host.and_then(|h| h.atomic_registry())) {
        Some(r) => r,
        None => return FAULT_HOST_CALL as u8,
    };
    let aop = match op {
        0 => crate::concurrent::AtomicU64Op::Load,
        1 => crate::concurrent::AtomicU64Op::Store,
        _ => crate::concurrent::AtomicU64Op::FetchAdd,
    };
    let res = if let Some((slot, closed_ptr, val_ptr)) = reg.clone_atomic_u64_slot(id) {
        let r = match slot.value() {
            crate::concurrent::Resource::Atomic(cell) => cell.execute_u64(aop, arg),
            _ => Err("closed, foreign or incorrect shared resource handle".into()),
        };
        if r.is_ok() {
            let raw_slot_idx = (id & 0xFFFFF) as usize;
            let target_cap = reg
                .live_atomic_count()
                .max(raw_slot_idx.saturating_add(1))
                .max(16)
                .next_power_of_two()
                .min(16384);
            if ctx.atomic_cache_slots.len() < target_cap {
                let new_mask = target_cap - 1;
                let mut new_slots = vec![super::EMPTY_ATOMIC_SLOT; target_cap];
                let mut new_pins: Vec<Option<crate::concurrent::TableSlot>> = vec![None; target_cap];
                let mut populated = 0usize;
                for (old_s, old_p) in ctx
                    .atomic_cache_slots
                    .drain(..)
                    .zip(ctx.atomic_cache_pins.drain(..))
                {
                    if old_s.id != 0 {
                        if let Some(pin) = old_p {
                            if !pin.is_closed() {
                                let dst = (old_s.id as usize) & new_mask;
                                if new_slots[dst].id == 0 {
                                    populated += 1;
                                }
                                new_slots[dst] = old_s;
                                new_pins[dst] = Some(pin);
                            }
                        }
                    }
                }
                ctx.atomic_cache_slots = new_slots;
                ctx.atomic_cache_pins = new_pins;
                ctx.atomic_cache_ptr = ctx.atomic_cache_slots.as_ptr();
                ctx.atomic_cache_mask = new_mask as u64;
                ctx.atomic_cache_populated = populated;
            }
            let idx = (id as usize) & (ctx.atomic_cache_mask as usize);
            let cur_id = ctx.atomic_cache_slots[idx].id;
            let can_install = if cur_id == 0 {
                ctx.atomic_cache_populated += 1;
                true
            } else if cur_id == id || ctx.last_atomic_miss_id == id {
                true
            } else {
                unsafe { *ctx.atomic_cache_slots[idx].closed_ptr != 0 }
            };
            if can_install {
                ctx.atomic_cache_slots[idx] = super::AtomicCacheSlot {
                    id,
                    closed_ptr,
                    val_ptr,
                    _pad: 0,
                };
                ctx.atomic_cache_pins[idx] = Some(slot);
            } else {
                ctx.last_atomic_miss_id = id;
            }
        } else {
            ctx.invalidate_atomic_cache_id(id);
        }
        r
    } else {
        ctx.invalidate_atomic_cache_id(id);
        Err("closed, foreign or incorrect shared resource handle".into())
    };
    write_result_u64_unmetered(ctx, res)
}

#[inline(always)]
fn write_result_opt_u64_unmetered(
    ctx: &mut JitContext,
    res: Result<Option<(u64, u64)>, String>,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::MAX;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
            0
        }
        Ok(Some((len, val))) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = val;
            ctx.ret_slots[3] = len;
            0
        }
        Err(msg) => write_err_unmetered(ctx, msg),
    }
}

#[cold]
#[inline(never)]
fn jit_pdict_get_u64_slow(raw: *mut JitContext, key: &[u8], little: bool) -> u8 {
    let res = {
        let ctx_ro = unsafe { &*raw };
        let Some(host) = ctx_ro.table_point_host else {
            return FAULT_HOST_CALL as u8;
        };
        let Some(r) = host.pdict_get_raw(key) else {
            return FAULT_HOST_CALL as u8;
        };
        r.map(|opt| opt.map(|b| {
            let s = b.as_slice();
            let val = if let Ok(arr) = <[u8; 8]>::try_from(s) {
                if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
            } else {
                0
            };
            (s.len() as u64, val)
        }))
    };
    let ctx = unsafe { &mut *raw };
    write_result_opt_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_pdict_get_u64_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
    little: u8,
) -> u8 {
    if klen == 8 && !kptr.is_null() {
        let k_ne = unsafe { (kptr as *const u64).read_unaligned() };
        return jit_pdict_get_k8_u64(raw, k_ne, little);
    }
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let little = little != 0;
    if let Some(cell) = unsafe { (*raw).pdict_cell } {
        let Ok(dict_ref) = cell.try_borrow() else { return FAULT_HOST_CALL as u8; };
        let found = dict_ref.as_deref().and_then(|d| d.get_general_ref(key)).map(|b| {
            let s = b.as_slice();
            let val = if let Ok(arr) = <[u8; 8]>::try_from(s) {
                if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
            } else {
                0
            };
            (s.len() as u64, val)
        });
        drop(dict_ref);
        let ctx = unsafe { &mut *raw };
        ctx.ret_slots[0] = 0;
        if let Some((len, val)) = found {
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = val;
            ctx.ret_slots[3] = len;
        } else {
            ctx.ret_slots[1] = u64::MAX;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
        }
        return 0;
    }
    jit_pdict_get_u64_slow(raw, key, little)
}

pub(super) extern "C" fn jit_pdict_get_k8_u64(
    raw: *mut JitContext,
    k_ne: u64,
    little: u8,
) -> u8 {
    if let Some(cell) = unsafe { (*raw).pdict_cell } {
        let Ok(dict_ref) = cell.try_borrow() else { return FAULT_HOST_CALL as u8; };
        if let Some(d) = dict_ref.as_deref() {
            if let Some(v_ne) = d.get_u64_ne(k_ne) {
                drop(dict_ref);
                let val = if little != 0 { u64::from_le(v_ne) } else { u64::from_be(v_ne) };
                let ctx = unsafe { &mut *raw };
                ctx.ret_slots[0] = 0;
                ctx.ret_slots[1] = 0;
                ctx.ret_slots[2] = val;
                ctx.ret_slots[3] = 8;
                return 0;
            }
            if d.has_general_entries() {
                let kb = k_ne.to_ne_bytes();
                if let Some(b) = d.get_general_ref(&kb) {
                    let s = b.as_slice();
                    let val = if let Ok(arr) = <[u8; 8]>::try_from(s) {
                        if little != 0 { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
                    } else {
                        0
                    };
                    let len = s.len() as u64;
                    drop(dict_ref);
                    let ctx = unsafe { &mut *raw };
                    ctx.ret_slots[0] = 0;
                    ctx.ret_slots[1] = 0;
                    ctx.ret_slots[2] = val;
                    ctx.ret_slots[3] = len;
                    return 0;
                }
            }
        }
        drop(dict_ref);
        let ctx = unsafe { &mut *raw };
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1] = u64::MAX;
        ctx.ret_slots[2] = 0;
        ctx.ret_slots[3] = 0;
        return 0;
    }
    jit_pdict_get_u64_slow(raw, &k_ne.to_ne_bytes(), little != 0)
}

pub(super) extern "C" fn jit_pdict_put_k8_v8_discard(
    raw: *mut JitContext,
    k_ne: u64,
    v_ne: u64,
) -> u8 {
    if let Some(cell) = unsafe { (*raw).pdict_cell } {
        let Ok(mut guard) = cell.try_borrow_mut() else { return FAULT_HOST_CALL as u8; };
        let _ = crate::process_dict::put_u64_ne_discard(&mut guard, k_ne, v_ne);
        let ctx = unsafe { &mut *raw };
        ctx.set_pdict_fast(guard.as_deref_mut());
        drop(guard);
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1] = u64::MAX;
        return 0;
    }
    jit_pdict_put_slow(raw, &k_ne.to_ne_bytes(), &v_ne.to_ne_bytes(), 1)
}

pub(super) extern "C" fn jit_pdict_erase_k8_discard(
    raw: *mut JitContext,
    k_ne: u64,
) -> u8 {
    if let Some(cell) = unsafe { (*raw).pdict_cell } {
        let Ok(mut guard) = cell.try_borrow_mut() else { return FAULT_HOST_CALL as u8; };
        crate::process_dict::erase_u64_ne_discard(&mut guard, k_ne);
        let ctx = unsafe { &mut *raw };
        ctx.set_pdict_fast(guard.as_deref_mut());
        drop(guard);
        ctx.ret_slots[0] = 0;
        ctx.ret_slots[1] = u64::MAX;
        return 0;
    }
    jit_pdict_erase_slow(raw, &k_ne.to_ne_bytes(), 1)
}

#[inline(always)]
fn write_result_opt_handle_unmetered(ctx: &mut JitContext, res: Result<Option<u64>, String>) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = u64::MAX;
            0
        }
        Ok(Some(v)) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = v;
            0
        }
        Err(msg) => write_err_unmetered(ctx, msg),
    }
}

#[cold]
#[inline(never)]
fn jit_table_get_len_host_slow(
    ctx: &mut JitContext,
    id: u64,
    key: &[u8],
    ordered: bool,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(r) = host.table_get_raw(ordered, id, key) else {
        return FAULT_HOST_CALL as u8;
    };
    write_result_opt_handle_unmetered(ctx, r.map(|opt| opt.map(|b| b.len() as u64)))
}

pub(super) extern "C" fn jit_table_get_len_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    ordered: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ordered = ordered != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_table_get_len_host_slow(ctx, id, key, ordered);
    };
    let res = if let Some(slot) = ctx.cached_table.as_ref().filter(|s| s.id == id && !s.is_closed()) {
        crate::concurrent::Registry::table_get_len_on_slot(slot, owner, ordered, key)
    } else if ctx.cached_table_id != id {
        ctx.cached_table_id = id;
        let Some(r) = reg.with_table_slot(id, |slot| {
            crate::concurrent::Registry::table_get_len_on_slot(slot, owner, ordered, key)
        }) else {
            return write_closed_handle_err(ctx);
        };
        r
    } else {
        let Some(slot) = resolve_table_slot_cold(ctx, reg, id) else {
            return write_closed_handle_err(ctx);
        };
        crate::concurrent::Registry::table_get_len_on_slot(slot, owner, ordered, key)
    };
    write_result_opt_handle_unmetered(ctx, res)
}

#[cold]
#[inline(never)]
fn jit_table_get_u64_host_slow(
    ctx: &mut JitContext,
    id: u64,
    key: &[u8],
    ordered: bool,
    little: bool,
) -> u8 {
    let Some(host) = ctx.table_point_host else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(r) = host.table_get_raw(ordered, id, key) else {
        return FAULT_HOST_CALL as u8;
    };
    let res = r.map(|opt| opt.map(|b| {
        let s = b.as_slice();
        let val = if let Ok(arr) = <[u8; 8]>::try_from(s) {
            if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
        } else {
            0
        };
        (s.len() as u64, val)
    }));
    write_result_opt_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_table_get_u64_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    flags: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ordered = (flags & 1) != 0;
    let little = (flags & 2) != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return jit_table_get_u64_host_slow(ctx, id, key, ordered, little);
    };
    let res = if let Some(slot) = ctx.cached_table.as_ref().filter(|s| s.id == id && !s.is_closed()) {
        crate::concurrent::Registry::table_get_u64_on_slot(slot, owner, ordered, key, little)
    } else if ctx.cached_table_id != id {
        ctx.cached_table_id = id;
        let Some(r) = reg.with_table_slot(id, |slot| {
            crate::concurrent::Registry::table_get_u64_on_slot(slot, owner, ordered, key, little)
        }) else {
            return write_closed_handle_err(ctx);
        };
        r
    } else {
        let Some(slot) = resolve_table_slot_cold(ctx, reg, id) else {
            return write_closed_handle_err(ctx);
        };
        crate::concurrent::Registry::table_get_u64_on_slot(slot, owner, ordered, key, little)
    };
    write_result_opt_u64_unmetered(ctx, res)
}

#[inline(always)]
fn write_result_opt_scalar_unmetered(ctx: &mut JitContext, res: Result<Option<u64>, String>) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = 0;
            0
        }
        Ok(Some(v)) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 1;
            ctx.ret_slots[2] = v;
            0
        }
        Err(msg) => write_err_unmetered(ctx, msg),
    }
}

pub(super) extern "C" fn jit_cache_get_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = crate::concurrent::Registry::cache_get_on_slot(slot, owner, key);
    write_result_opt_small_bytes_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_cache_get_u64_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    little: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let little = little != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = crate::concurrent::Registry::cache_get_u64_on_slot(slot, owner, key, little);
    write_result_opt_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_cache_put_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    vptr: *const u8,
    vlen: usize,
    ttl_ms: u64,
    with_ttl: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let Some(val) = (unsafe { raw_bytes(vptr, vlen) }) else { return FAULT_INVALID_VALUE as u8; };
    let with_ttl = with_ttl != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = if with_ttl {
        crate::concurrent::Registry::cache_put_ex_on_slot(slot, owner, key, val, ttl_ms).map(u64::from)
    } else {
        crate::concurrent::Registry::cache_put_on_slot(slot, owner, key, val).map(u64::from)
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_cache_key_op_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    op: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    if op == 2 {
        let res = crate::concurrent::Registry::cache_ttl_on_slot(slot, owner, key);
        return write_result_opt_scalar_unmetered(ctx, res);
    }
    let res = if op == 0 {
        crate::concurrent::Registry::cache_remove_on_slot(slot, owner, key).map(u64::from)
    } else {
        crate::concurrent::Registry::cache_touch_on_slot(slot, owner, key).map(u64::from)
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_bag_kv_bytes(
    raw: *mut JitContext,
    id: u64,
    kptr: *const u8,
    klen: usize,
    vptr: *const u8,
    vlen: usize,
    flags: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else { return FAULT_INVALID_VALUE as u8; };
    let Some(val) = (unsafe { raw_bytes(vptr, vlen) }) else { return FAULT_INVALID_VALUE as u8; };
    let duplicate = (flags & 1) != 0;
    let op = flags >> 1;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = match op {
        0 => crate::concurrent::Registry::bag_insert_on_slot(slot, owner, duplicate, key, val).map(u64::from),
        1 => crate::concurrent::Registry::bag_contains_on_slot(slot, owner, duplicate, key, val).map(u64::from),
        _ => crate::concurrent::Registry::bag_delete_object_on_slot(slot, owner, duplicate, key, val),
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_zset_score_bytes(
    raw: *mut JitContext,
    id: u64,
    mptr: *const u8,
    mlen: usize,
    score_bits: u64,
    incr: u8,
) -> u8 {
    let Some(member) = (unsafe { raw_bytes(mptr, mlen) }) else { return FAULT_INVALID_VALUE as u8; };
    let score = f64::from_bits(score_bits);
    let incr = incr != 0;
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    let res = if incr {
        crate::concurrent::Registry::zset_zincrby_on_slot(slot, owner, member, score).map(f64::to_bits)
    } else {
        crate::concurrent::Registry::zset_zadd_on_slot(slot, owner, member, score).map(u64::from)
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_zset_member_bytes(
    raw: *mut JitContext,
    id: u64,
    mptr: *const u8,
    mlen: usize,
    op: u8,
) -> u8 {
    let Some(member) = (unsafe { raw_bytes(mptr, mlen) }) else { return FAULT_INVALID_VALUE as u8; };
    let ctx = unsafe { &mut *raw };
    let Some((owner, reg)) = ctx.table_registry else {
        return FAULT_HOST_CALL as u8;
    };
    let Some(slot) = resolve_table_slot(ctx, reg, id) else {
        return write_closed_handle_err(ctx);
    };
    if op == 2 {
        let res = crate::concurrent::Registry::zset_zrem_on_slot(slot, owner, member).map(u64::from);
        return write_result_u64_unmetered(ctx, res);
    }
    let res = match op {
        0 => crate::concurrent::Registry::zset_zrank_on_slot(slot, owner, member, false),
        1 => crate::concurrent::Registry::zset_zrank_on_slot(slot, owner, member, true),
        _ => crate::concurrent::Registry::zset_zscore_on_slot(slot, owner, member).map(|o| o.map(f64::to_bits)),
    };
    write_result_opt_scalar_unmetered(ctx, res)
}

pub(super) fn inline_const_table_spec(calls: &Calls, id: u32) -> Option<InlineConstTable> {
    let call = calls.get(id as usize)?;
    let Target::FlatConstTable(ref flat) = call.target else { return None; };
    if let (FlatKeys::Dense { min, .. }, Some(ref vals), Some(def_off)) =
        (&flat.keys, &flat.dense_scalar, flat.default_offset)
    {
        return Some(InlineConstTable::DenseScalar {
            min: *min,
            signed_key: flat.signed_key,
            ptr: vals.as_ptr() as usize,
            len: vals.len() as u64,
            default_val: flat.slots[def_off as usize],
        });
    }
    if let Some(ref oh) = flat.open_hash {
        return Some(InlineConstTable::OpenHashScalar {
            ptr: oh.entries.as_ptr() as usize,
            shift: oh.shift,
            empty_key: oh.empty_key,
            default_val: oh.default_val,
        });
    }
    None
}


#[inline]
fn write_ets_opt_u64_unmetered(ctx: &mut JitContext, res: Result<Option<u64>, String>) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = 0;
        }
        Ok(Some(v)) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 1;
            ctx.ret_slots[2] = v;
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.ret_slots[2] = 0;
            ctx.texts.push(msg);
        }
    }
    0
}

#[cold]
#[inline(never)]
fn jit_ets_insert_u64_4_slow(
    ctx: &mut JitContext,
    id: u64,
    c0: u64,
    c1: u64,
    c2: u64,
    c3: u64,
) -> u8 {
    let res = if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            crate::concurrent::Registry::ets_insert_u64_4_on_slot(slot, owner, c0, c1, c2, c3)
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    } else {
        Err("ets direct call requires actor table registry".into())
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_ets_insert_u64_4(
    ctx: *mut JitContext,
    id: u64,
    c0: u64,
    c1: u64,
    c2: u64,
    c3: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            if let crate::concurrent::Resource::Table(entry) = slot.value() {
                let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
                if entry.check_access_fast(owner, creator, true) {
                    if let Some(t) = entry.ets_set() {
                        if let Some(ok) = t.insert_u64_4_fast([c0, c1, c2, c3]) {
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = u64::from(ok);
                            return 0;
                        }
                    }
                }
            }
        }
    }
    jit_ets_insert_u64_4_slow(ctx, id, c0, c1, c2, c3)
}

#[cold]
#[inline(never)]
fn jit_ets_lookup_element_u64_slow(ctx: &mut JitContext, id: u64, key: u64, col: u64) -> u8 {
    let res = if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            crate::concurrent::Registry::ets_lookup_element_u64_on_slot(slot, owner, key, col)
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    } else {
        Err("ets direct call requires actor table registry".into())
    };
    write_ets_opt_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_ets_lookup_element_u64(
    ctx: *mut JitContext,
    id: u64,
    key: u64,
    col: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            if let crate::concurrent::Resource::Table(entry) = slot.value() {
                let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
                if entry.check_access_fast(owner, creator, false) {
                    if let Some(t) = entry.ets_set() {
                        if let Some(found) = t.lookup_element_u64_col(key, col as usize) {
                            ctx.ret_slots[0] = 0;
                            match found {
                                Some(v) => {
                                    ctx.ret_slots[1] = 1;
                                    ctx.ret_slots[2] = v;
                                }
                                None => {
                                    ctx.ret_slots[1] = 0;
                                    ctx.ret_slots[2] = 0;
                                }
                            }
                            return 0;
                        }
                    }
                }
            }
        }
    }
    jit_ets_lookup_element_u64_slow(ctx, id, key, col)
}

#[cold]
#[inline(never)]
fn jit_ets_update_counter_u64_slow(
    ctx: &mut JitContext,
    id: u64,
    key: u64,
    col: u64,
    delta: i64,
) -> u8 {
    let res = if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            crate::concurrent::Registry::ets_update_counter_u64_on_slot(slot, owner, key, col, delta)
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    } else {
        Err("ets direct call requires actor table registry".into())
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_ets_update_counter_u64(
    ctx: *mut JitContext,
    id: u64,
    key: u64,
    col: u64,
    delta: i64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            if let crate::concurrent::Resource::Table(entry) = slot.value() {
                let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
                if entry.check_access_fast(owner, creator, true) {
                    if let Some(t) = entry.ets_set() {
                        if let Some(next) = t.update_counter_u64_col(key, col as usize, delta) {
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = next as u64;
                            return 0;
                        }
                    }
                }
            }
        }
    }
    jit_ets_update_counter_u64_slow(ctx, id, key, col, delta)
}

#[cold]
#[inline(never)]
fn jit_ets_update_element_u64_slow(
    ctx: &mut JitContext,
    id: u64,
    key: u64,
    col: u64,
    val: u64,
) -> u8 {
    let res = if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            crate::concurrent::Registry::ets_update_element_u64_on_slot(slot, owner, key, col, val)
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    } else {
        Err("ets direct call requires actor table registry".into())
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_ets_update_element_u64(
    ctx: *mut JitContext,
    id: u64,
    key: u64,
    col: u64,
    val: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            if let crate::concurrent::Resource::Table(entry) = slot.value() {
                let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
                if entry.check_access_fast(owner, creator, true) {
                    if let Some(t) = entry.ets_set() {
                        if let Some(ok) = t.update_element_u64_col(key, col as usize, val) {
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = u64::from(ok);
                            return 0;
                        }
                    }
                }
            }
        }
    }
    jit_ets_update_element_u64_slow(ctx, id, key, col, val)
}

#[cold]
#[inline(never)]
fn jit_ets_member_u64_slow(ctx: &mut JitContext, id: u64, key: u64) -> u8 {
    let res = if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            crate::concurrent::Registry::ets_member_u64_on_slot(slot, owner, key)
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    } else {
        Err("ets direct call requires actor table registry".into())
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_ets_member_u64(
    ctx: *mut JitContext,
    id: u64,
    key: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            if let crate::concurrent::Resource::Table(entry) = slot.value() {
                let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
                if entry.check_access_fast(owner, creator, false) {
                    if let Some(t) = entry.ets_set() {
                        if let Some(ok) = t.member_u64_fast(key) {
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = u64::from(ok);
                            return 0;
                        }
                    }
                }
            }
        }
    }
    jit_ets_member_u64_slow(ctx, id, key)
}

#[cold]
#[inline(never)]
fn jit_ets_delete_u64_slow(ctx: &mut JitContext, id: u64, key: u64) -> u8 {
    let res = if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            crate::concurrent::Registry::ets_delete_u64_on_slot(slot, owner, key)
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    } else {
        Err("ets direct call requires actor table registry".into())
    };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_ets_delete_u64(
    ctx: *mut JitContext,
    id: u64,
    key: u64,
) -> u8 {
    let ctx = unsafe { &mut *ctx };
    if let Some((owner, reg)) = ctx.table_registry {
        if let Some(slot) = get_or_cache_table_slot(&mut ctx.cached_table, reg, id) {
            if let crate::concurrent::Resource::Table(entry) = slot.value() {
                let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
                if entry.check_access_fast(owner, creator, true) {
                    if let Some(t) = entry.ets_set() {
                        if let Some(ok) = t.delete_u64_fast(key) {
                            ctx.ret_slots[0] = 0;
                            ctx.ret_slots[1] = u64::from(ok);
                            return 0;
                        }
                    } else if let Some(t) = entry.ets_ordered_set() {
                        let ok = t.delete(cel_table::ets::KeyRef::U64(key));
                        ctx.ret_slots[0] = 0;
                        ctx.ret_slots[1] = u64::from(ok);
                        return 0;
                    }
                }
            }
        }
    }
    jit_ets_delete_u64_slow(ctx, id, key)
}

pub(super) extern "C" fn jit_pterm_get_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let found = {
        let ctx_ro = unsafe { &*raw };
        let Some(reg) = ctx_ro
            .table_registry
            .map(|(_, r)| r)
            .or_else(|| ctx_ro.table_point_host.and_then(|h| h.atomic_registry()))
        else {
            return FAULT_HOST_CALL as u8;
        };
        reg.pterm_get(key)
    };
    let ctx = unsafe { &mut *raw };
    write_result_opt_small_bytes_unmetered(ctx, Ok(found))
}

pub(super) extern "C" fn jit_pterm_get_len_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let found = {
        let ctx_ro = unsafe { &*raw };
        let Some(reg) = ctx_ro
            .table_registry
            .map(|(_, r)| r)
            .or_else(|| ctx_ro.table_point_host.and_then(|h| h.atomic_registry()))
        else {
            return FAULT_HOST_CALL as u8;
        };
        reg.pterm_get_len(key)
    };
    let ctx = unsafe { &mut *raw };
    write_result_opt_handle_unmetered(ctx, Ok(found))
}

pub(super) extern "C" fn jit_pterm_get_u64_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
    little: u8,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let found = {
        let ctx_ro = unsafe { &*raw };
        let Some(reg) = ctx_ro
            .table_registry
            .map(|(_, r)| r)
            .or_else(|| ctx_ro.table_point_host.and_then(|h| h.atomic_registry()))
        else {
            return FAULT_HOST_CALL as u8;
        };
        reg.pterm_get_u64(key, little != 0)
    };
    let ctx = unsafe { &mut *raw };
    ctx.ret_slots[0] = 0;
    if let Some((len, val)) = found {
        ctx.ret_slots[1] = 0;
        ctx.ret_slots[2] = val;
        ctx.ret_slots[3] = len;
    } else {
        ctx.ret_slots[1] = u64::MAX;
        ctx.ret_slots[2] = 0;
        ctx.ret_slots[3] = 0;
    }
    0
}

pub(super) extern "C" fn jit_pterm_put_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
    vptr: *const u8,
    vlen: usize,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let Some(val) = (unsafe { raw_bytes(vptr, vlen) }) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let res = {
        let ctx_ro = unsafe { &*raw };
        let Some(reg) = ctx_ro
            .table_registry
            .map(|(_, r)| r)
            .or_else(|| ctx_ro.table_point_host.and_then(|h| h.atomic_registry()))
        else {
            return FAULT_HOST_CALL as u8;
        };
        reg.pterm_put(key, val).map(u64::from)
    };
    let ctx = unsafe { &mut *raw };
    write_result_u64_unmetered(ctx, res)
}

pub(super) extern "C" fn jit_pterm_erase_bytes(
    raw: *mut JitContext,
    kptr: *const u8,
    klen: usize,
) -> u8 {
    let Some(key) = (unsafe { raw_bytes(kptr, klen) }) else {
        return FAULT_INVALID_VALUE as u8;
    };
    let changed = {
        let ctx_ro = unsafe { &*raw };
        let Some(reg) = ctx_ro
            .table_registry
            .map(|(_, r)| r)
            .or_else(|| ctx_ro.table_point_host.and_then(|h| h.atomic_registry()))
        else {
            return FAULT_HOST_CALL as u8;
        };
        reg.pterm_erase(key)
    };
    let ctx = unsafe { &mut *raw };
    ctx.ret_slots[0] = 0;
    ctx.ret_slots[1] = u64::from(changed);
    0
}

pub(super) extern "C" fn jit_atomic_array_u64(
    raw: *mut JitContext,
    op: u8,
    id: u64,
    index: u64,
    arg: u64,
) -> u8 {
    let ctx = unsafe { &mut *raw };
    let reg = match ctx
        .table_registry
        .map(|(_, r)| r)
        .or_else(|| ctx.table_point_host.and_then(|h| h.atomic_registry()))
    {
        Some(r) => r,
        None => return FAULT_HOST_CALL as u8,
    };
    let aop = match op {
        0 => crate::concurrent::AtomicU64Op::Load,
        1 => crate::concurrent::AtomicU64Op::Store,
        _ => crate::concurrent::AtomicU64Op::FetchAdd,
    };
    let res = if let Some((slot, closed_ptr, val_ptr, arr_len)) = reg.clone_atomic_u64_array_slot(id) {
        let r = match slot.value() {
            crate::concurrent::Resource::Atomic(cell) => cell.execute_array_u64(aop, index, arg),
            _ => Err("closed, foreign or incorrect shared resource handle".into()),
        };
        if r.is_ok() && arr_len > 0 {
            let raw_slot_idx = (id & 0xFFFFF) as usize;
            let target_cap = reg
                .live_atomic_count()
                .max(raw_slot_idx.saturating_add(1))
                .max(16)
                .next_power_of_two()
                .min(16384);
            if ctx.atomic_cache_slots.len() < target_cap {
                let new_mask = target_cap - 1;
                let mut new_slots = vec![super::EMPTY_ATOMIC_SLOT; target_cap];
                let mut new_pins: Vec<Option<crate::concurrent::TableSlot>> = vec![None; target_cap];
                let mut populated = 0usize;
                for (old_s, old_p) in ctx
                    .atomic_cache_slots
                    .drain(..)
                    .zip(ctx.atomic_cache_pins.drain(..))
                {
                    if old_s.id != 0 {
                        if let Some(pin) = old_p {
                            if !pin.is_closed() {
                                let dst = (old_s.id as usize) & new_mask;
                                if new_slots[dst].id == 0 {
                                    populated += 1;
                                }
                                new_slots[dst] = old_s;
                                new_pins[dst] = Some(pin);
                            }
                        }
                    }
                }
                ctx.atomic_cache_slots = new_slots;
                ctx.atomic_cache_pins = new_pins;
                ctx.atomic_cache_ptr = ctx.atomic_cache_slots.as_ptr();
                ctx.atomic_cache_mask = new_mask as u64;
                ctx.atomic_cache_populated = populated;
            }
            let idx = (id as usize) & (ctx.atomic_cache_mask as usize);
            let cur_id = ctx.atomic_cache_slots[idx].id;
            let can_install = if cur_id == 0 {
                ctx.atomic_cache_populated += 1;
                true
            } else if cur_id == id || ctx.last_atomic_miss_id == id {
                true
            } else {
                unsafe { *ctx.atomic_cache_slots[idx].closed_ptr != 0 }
            };
            if can_install {
                ctx.atomic_cache_slots[idx] = super::AtomicCacheSlot {
                    id,
                    closed_ptr,
                    val_ptr,
                    _pad: arr_len as u64,
                };
                ctx.atomic_cache_pins[idx] = Some(slot);
            } else {
                ctx.last_atomic_miss_id = id;
            }
        }
        r
    } else {
        ctx.invalidate_atomic_cache_id(id);
        // Check if id exists as a non-u64-array atomic (type mismatch error vs closed handle error).
        reg.atomic_array_u64(aop, id, index, arg)
    };
    write_result_u64_unmetered(ctx, res)
}


fn fast_term_words_to_scalar(
    kind: cel_table::ets::ScalarKind,
    words: [u64; 3],
) -> Option<u64> {
    use cel_table::ets::ScalarKind;
    match (kind, words[0]) {
        (ScalarKind::U64, 3) => Some(words[1]),
        (ScalarKind::I64, 2) => Some(words[1]),
        (ScalarKind::F64, 4) => Some(words[1]),
        (ScalarKind::Bool, 1) => Some(u64::from(words[1] != 0)),
        (ScalarKind::Atom, 5) => Some(words[1]),
        (ScalarKind::Char, 20) => Some(words[1]),
        _ => None,
    }
}

fn fast_term_words_to_var(
    ctx: &JitContext,
    kind: cel_table::ets::VarKind,
    words: [u64; 3],
) -> Option<Option<cel_table::SmallBytes>> {
    use cel_table::ets::VarKind;
    match (kind, words[0]) {
        (VarKind::String, 6) => {
            let s = super::text::resolve_str(ctx, words[1])?;
            Some(Some(cel_table::SmallBytes::from_slice(s.as_bytes())))
        }
        (VarKind::Binary | VarKind::Encoded, 7) => {
            let b = super::binary::binary_slice_headers(&ctx.binary_headers, words[1] as usize)?;
            Some(Some(cel_table::SmallBytes::from_slice(b)))
        }
        (VarKind::Term, _) => None,
        _ => Some(None),
    }
}

fn fast_decode_ets_row_from_term(
    ctx: &JitContext,
    schema: &cel_table::ets::RowSchema,
    row_words: [u64; 3],
) -> Option<Result<cel_table::ets::RowPayload, String>> {
    use cel_table::ets::{ColSlot, RowPayload, VarKind};
    if !matches!(row_words[0], 8 | 9) {
        return None;
    }
    if schema
        .cols
        .iter()
        .any(|c| matches!(c.slot, ColSlot::Var { kind: VarKind::Term, .. }))
    {
        return None;
    }
    let v_idx = row_words[1] as usize;
    let vlen = ctx
        .vec_headers
        .get(v_idx)
        .map(|h| h.len as usize)
        .or_else(|| ctx.vecs.get(v_idx).map(|v| v.len()))?;
    let elem_slots = ctx.vecs.get(v_idx)?.elem_slots;
    if elem_slots != 1 {
        return None;
    }
    if vlen != schema.cols.len() {
        return Some(Err(format!(
            "ets row has {} columns, expected {}",
            vlen,
            schema.cols.len()
        )));
    }
    let handles = ctx.vecs.get(v_idx)?.data.as_slice().get(..vlen)?;
    let mut fixed = [0u64; 8];
    let mut fixed_vec = if schema.fixed_count > 8 {
        vec![0u64; schema.fixed_count]
    } else {
        Vec::new()
    };
    const EMPTY_SB: cel_table::SmallBytes = cel_table::SmallBytes::new();
    let mut vars_stack = [EMPTY_SB; 8];
    let mut vars_vec = if schema.var_count > 8 {
        Vec::with_capacity(schema.var_count)
    } else {
        Vec::new()
    };
    let mut var_pos = 0usize;
    for (col_idx, (desc, &ch)) in schema.cols.iter().zip(handles.iter()).enumerate() {
        let (_, cw) = super::term_arena::read_term_node(ctx, ch)?;
        match desc.slot {
            ColSlot::Fixed { slot, kind } => {
                let Some(word) = fast_term_words_to_scalar(kind, cw) else {
                    return Some(Err(format!("ets column {col_idx} scalar type mismatch")));
                };
                if schema.fixed_count <= 8 {
                    fixed[slot as usize] = word;
                } else {
                    fixed_vec[slot as usize] = word;
                }
            }
            ColSlot::Var { kind, .. } => {
                let Some(sb_opt) = fast_term_words_to_var(ctx, kind, cw)? else {
                    return Some(Err(format!("ets column {col_idx} var type mismatch")));
                };
                if schema.var_count <= 8 {
                    vars_stack[var_pos] = sb_opt;
                    var_pos += 1;
                } else {
                    vars_vec.push(sb_opt);
                }
            }
        }
    }
    let fixed_slice = if schema.fixed_count <= 8 {
        &fixed[..schema.fixed_count]
    } else {
        fixed_vec.as_slice()
    };
    let vars_slice = if schema.var_count <= 8 {
        &vars_stack[..var_pos]
    } else {
        vars_vec.as_slice()
    };
    Some(RowPayload::build(schema, fixed_slice, vars_slice).map_err(crate::concurrent::ets_bridge::err_msg))
}

fn fast_with_ets_key_from_term<R>(
    ctx: &JitContext,
    schema: &cel_table::ets::RowSchema,
    key_words: [u64; 3],
    f: impl FnOnce(cel_table::ets::KeyRef<'_>) -> Result<R, String>,
) -> Option<Result<R, String>> {
    use cel_table::ets::{KeyKind, KeyRef};
    match (&schema.key_kind, key_words[0]) {
        (KeyKind::SingleU64 { .. }, 3 | 5 | 20) => Some(f(KeyRef::U64(key_words[1]))),
        (KeyKind::SingleU64 { .. }, 1) => Some(f(KeyRef::U64(u64::from(key_words[1] != 0)))),
        (KeyKind::SingleI64 { .. }, 2) => Some(f(KeyRef::I64(key_words[1] as i64))),
        (KeyKind::SingleF64 { .. }, 4) => Some(f(KeyRef::F64(f64::from_bits(key_words[1])))),
        (KeyKind::SingleBytes { .. }, 7) => {
            let b = super::binary::binary_slice_headers(&ctx.binary_headers, key_words[1] as usize)?;
            Some(f(KeyRef::Bytes(b)))
        }
        (KeyKind::SingleBytes { .. }, 6) => {
            let s = super::text::resolve_str(ctx, key_words[1])?;
            Some(f(KeyRef::Bytes(s.as_bytes())))
        }
        (KeyKind::Tuple(_) | KeyKind::SingleTerm { .. }, _) => None,
        _ => Some(Err("ets key type mismatch".into())),
    }
}

fn try_fast_ets_insert_or_del_obj(
    ctx: &mut JitContext,
    call: &Call,
    if_absent: bool,
    delete_obj: bool,
) -> Option<u8> {
    if call.arguments.len() != 2 {
        return None;
    }
    if !super::host_heap::is_std_term_shape(&call.arguments[1].0) {
        return None;
    }
    let r = &call.arguments[1].1;
    if r.len() != 3 {
        return None;
    }
    let row_words = [ctx.arg_slots[r.start], ctx.arg_slots[r.start + 1], ctx.arg_slots[r.start + 2]];
    if !matches!(row_words[0], 8 | 9) {
        return None;
    }
    // Sync any JIT-inline Vec push (`vec_headers.len` -> `vecs.data.len`) before decoding tuple columns.
    super::vec::sync_vec_len(ctx, row_words[1] as usize);
    if ctx.fault != super::FAULT_NONE {
        return None;
    }
    if ctx.text_fast_handle != u64::MAX {
        ctx.sync_text_fast();
    }
    let (owner, reg) = ctx.table_registry?;
    let id = ctx.arg_slots[0];
    if !ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed()) {
        ctx.cached_table = reg.clone_table_slot(id);
    }
    let res: Result<bool, String> = {
        if let Some(slot) = ctx.cached_table.as_ref() {
            let crate::concurrent::Resource::Table(entry) = slot.value() else {
                return None;
            };
            let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
            if !entry.check_access_fast(owner, creator, true) {
                return None;
            }
            let schema = entry.ets_schema()?;
            let row_res = fast_decode_ets_row_from_term(ctx, schema, row_words)?;
            match row_res {
                Ok(row) => {
                    if delete_obj {
                        Ok(entry.ets_delete_obj(&row)?)
                    } else {
                        Ok(entry.ets_insert_row(row, if_absent)?)
                    }
                }
                Err(e) => Err(e),
            }
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    };
    Some(finish_result_bool(ctx, res))
}

fn try_fast_ets_key_bool(ctx: &mut JitContext, call: &Call, is_delete: bool) -> Option<u8> {
    if call.arguments.len() != 2 || !super::host_heap::is_std_term_shape(&call.arguments[1].0) {
        return None;
    }
    let r = &call.arguments[1].1;
    if r.len() != 3 {
        return None;
    }
    let key_words = [ctx.arg_slots[r.start], ctx.arg_slots[r.start + 1], ctx.arg_slots[r.start + 2]];
    if key_words[0] == 6 && ctx.text_fast_handle == key_words[1] {
        ctx.sync_text_fast();
    }
    let (owner, reg) = ctx.table_registry?;
    let id = ctx.arg_slots[0];
    if !ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed()) {
        ctx.cached_table = reg.clone_table_slot(id);
    }
    let res: Result<bool, String> = {
        if let Some(slot) = ctx.cached_table.as_ref() {
            let crate::concurrent::Resource::Table(entry) = slot.value() else {
                return None;
            };
            let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
            if !entry.check_access_fast(owner, creator, is_delete) {
                return None;
            }
            let schema = entry.ets_schema()?;
            fast_with_ets_key_from_term(ctx, schema, key_words, |k| {
                if is_delete {
                    entry.ets_delete_key(k).ok_or_else(|| "unsupported ets table kind".to_string())?
                } else {
                    entry.ets_member_key(k).ok_or_else(|| "unsupported ets table kind".to_string())?
                }
            })?
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    };
    Some(finish_result_bool(ctx, res))
}

fn try_fast_ets_update_element(ctx: &mut JitContext, call: &Call) -> Option<u8> {
    use cel_table::ets::{CellValue, ColSlot};
    if call.arguments.len() != 4
        || !super::host_heap::is_std_term_shape(&call.arguments[1].0)
        || !super::host_heap::is_std_term_shape(&call.arguments[3].0)
    {
        return None;
    }
    let kr = &call.arguments[1].1;
    let cr = &call.arguments[2].1;
    let vr = &call.arguments[3].1;
    if kr.len() != 3 || cr.len() != 1 || vr.len() != 3 {
        return None;
    }
    let key_words = [ctx.arg_slots[kr.start], ctx.arg_slots[kr.start + 1], ctx.arg_slots[kr.start + 2]];
    let col = ctx.arg_slots[cr.start] as usize;
    let val_words = [ctx.arg_slots[vr.start], ctx.arg_slots[vr.start + 1], ctx.arg_slots[vr.start + 2]];
    if (key_words[0] == 6 && ctx.text_fast_handle == key_words[1])
        || (val_words[0] == 6 && ctx.text_fast_handle == val_words[1])
    {
        ctx.sync_text_fast();
    }
    let (owner, reg) = ctx.table_registry?;
    let id = ctx.arg_slots[0];
    if !ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed()) {
        ctx.cached_table = reg.clone_table_slot(id);
    }
    let res: Result<bool, String> = {
        if let Some(slot) = ctx.cached_table.as_ref() {
            let crate::concurrent::Resource::Table(entry) = slot.value() else {
                return None;
            };
            let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
            if !entry.check_access_fast(owner, creator, true) {
                return None;
            }
            if entry.ets_set().is_none() && entry.ets_ordered_set().is_none() {
                return None;
            }
            let schema = entry.ets_schema()?;
            let desc = schema.cols.get(col)?;
            let cell_res: Result<CellValue, String> = match desc.slot {
                ColSlot::Fixed { kind, .. } => match fast_term_words_to_scalar(kind, val_words) {
                    Some(w) => Ok(CellValue::Scalar(w)),
                    None => Err(format!("ets column {col} scalar type mismatch")),
                },
                ColSlot::Var { kind, .. } => match fast_term_words_to_var(ctx, kind, val_words)? {
                    Some(sb_opt) => Ok(CellValue::Bytes(sb_opt)),
                    None => Err(format!("ets column {col} var type mismatch")),
                },
            };
            match cell_res {
                Ok(cell) => fast_with_ets_key_from_term(ctx, schema, key_words, |k| {
                    entry.ets_update_set_element(k, col, cell).unwrap()
                })?,
                Err(e) => Err(e),
            }
        } else {
            Err("closed, foreign or incorrect shared resource handle".into())
        }
    };
    Some(finish_result_bool(ctx, res))
}

fn finish_result_opt_term_words(
    ctx: &mut JitContext,
    res: Result<Option<[u64; 3]>, String>,
) -> u8 {
    match res {
        Ok(None) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 0;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
            ctx.ret_slots[4] = 0;
        }
        Ok(Some([t, w0, w1])) => {
            ctx.ret_slots[0] = 0;
            ctx.ret_slots[1] = 1;
            ctx.ret_slots[2] = t;
            ctx.ret_slots[3] = w0;
            ctx.ret_slots[4] = w1;
        }
        Err(msg) => {
            if !super::map::check_mem(ctx, msg.capacity()) {
                return FAULT_MEMORY as u8;
            }
            ctx.ret_slots[0] = 1;
            ctx.ret_slots[1] = ctx.texts.len() as u64;
            ctx.ret_slots[2] = 0;
            ctx.ret_slots[3] = 0;
            ctx.ret_slots[4] = 0;
            ctx.texts.push(msg);
        }
    }
    ctx.slice_fuel -= 2;
    if ctx.slice_fuel <= 0 {
        return super::jit_safepoint(ctx);
    }
    0
}

fn encode_ets_col_to_term_words(
    ctx: &mut JitContext,
    slot_desc: cel_table::ets::ColSlot,
    fixed_word: u64,
    var_sb: Option<&cel_table::SmallBytes>,
) -> Option<Result<[u64; 3], u8>> {
    use cel_table::ets::{ColSlot, ScalarKind, VarKind};
    match slot_desc {
        ColSlot::Fixed { kind, .. } => Some(Ok(match kind {
            ScalarKind::U64 => [3, fixed_word, 0],
            ScalarKind::I64 => [2, fixed_word, 0],
            ScalarKind::F64 => [4, fixed_word, 0],
            ScalarKind::Bool => [1, u64::from(fixed_word != 0), 0],
            ScalarKind::Atom => [5, fixed_word, 0],
            ScalarKind::Char => [20, fixed_word, 0],
        })),
        ColSlot::Var { kind, .. } => {
            let sb = var_sb?;
            match kind {
                VarKind::String => {
                    let Ok(s) = std::str::from_utf8(sb.as_slice()) else {
                        return None;
                    };
                    if s.len() > 23 && !super::map::check_mem(ctx, s.len()) {
                        return Some(Err(FAULT_MEMORY as u8));
                    }
                    Some(Ok([6, ctx.texts.push_str_slice(s), 0]))
                }
                VarKind::Binary | VarKind::Encoded => {
                    let slice = sb.as_slice();
                    let extra = (if slice.len() > super::binary::INLINE_BIN_CAP { slice.len() } else { 0 })
                        + size_of::<super::vec::VecHeader<u8>>();
                    if !super::map::check_mem(ctx, extra) {
                        return Some(Err(FAULT_MEMORY as u8));
                    }
                    let Some(bh) = super::binary::push_small_bytes(ctx, sb.clone()) else {
                        return Some(Err(FAULT_MEMORY as u8));
                    };
                    Some(Ok([7, bh, 0]))
                }
                VarKind::Term => None,
            }
        }
    }
}

fn try_fast_ets_lookup_element(
    ctx: &mut JitContext,
    call: &Call,
    _term_shape_id: Option<u32>,
) -> Option<u8> {
    use cel_table::ets::{CellValue, ColSlot, VarKind};
    if call.arguments.len() != 3 || !super::host_heap::is_std_term_shape(&call.arguments[1].0) {
        return None;
    }
    let kr = &call.arguments[1].1;
    let cr = &call.arguments[2].1;
    if kr.len() != 3 || cr.len() != 1 || ctx.ret_slots.len() < 5 {
        return None;
    }
    let key_words = [ctx.arg_slots[kr.start], ctx.arg_slots[kr.start + 1], ctx.arg_slots[kr.start + 2]];
    let col = ctx.arg_slots[cr.start] as usize;
    if key_words[0] == 6 && ctx.text_fast_handle == key_words[1] {
        ctx.sync_text_fast();
    }
    let (owner, reg) = ctx.table_registry?;
    let id = ctx.arg_slots[0];
    if !ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed()) {
        ctx.cached_table = reg.clone_table_slot(id);
    }
    let (col_slot_opt, cell_res): (Option<ColSlot>, Result<Option<CellValue>, String>) = {
        if let Some(slot) = ctx.cached_table.as_ref() {
            let crate::concurrent::Resource::Table(entry) = slot.value() else {
                return None;
            };
            let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
            if !entry.check_access_fast(owner, creator, false) {
                return None;
            }
            if entry.ets_set().is_none() && entry.ets_ordered_set().is_none() {
                return None;
            }
            let schema = entry.ets_schema()?;
            let col_slot = schema.cols.get(col).map(|d| d.slot);
            if matches!(col_slot, Some(ColSlot::Var { kind: VarKind::Term, .. })) {
                return None;
            }
            let res = fast_with_ets_key_from_term(ctx, schema, key_words, |k| {
                entry.ets_lookup_set_element(k, col).unwrap()
            })?;
            (col_slot, res)
        } else {
            (None, Err("closed, foreign or incorrect shared resource handle".into()))
        }
    };
    match cell_res {
        Ok(None) => Some(finish_result_opt_term_words(ctx, Ok(None))),
        Ok(Some(cell)) => {
            let desc_slot = col_slot_opt?;
            let words = match cell {
                CellValue::Scalar(w) => match encode_ets_col_to_term_words(ctx, desc_slot, w, None)? {
                    Ok(w) => w,
                    Err(code) => return Some(code),
                },
                CellValue::Bytes(sb) => match encode_ets_col_to_term_words(ctx, desc_slot, 0, Some(&sb))? {
                    Ok(w) => w,
                    Err(code) => return Some(code),
                },
            };
            Some(finish_result_opt_term_words(ctx, Ok(Some(words))))
        }
        Err(e) => Some(finish_result_opt_term_words(ctx, Err(e))),
    }
}

fn try_fast_ets_lookup(
    ctx: &mut JitContext,
    call: &Call,
    term_shape_id: Option<u32>,
) -> Option<u8> {
    use cel_table::ets::{ColSlot, RowPayload, ScalarKind, VarKind};
    let ts_id = term_shape_id?;
    if call.arguments.len() != 2 || !super::host_heap::is_std_term_shape(&call.arguments[1].0) {
        return None;
    }
    let kr = &call.arguments[1].1;
    if kr.len() != 3 || ctx.ret_slots.len() < 5 {
        return None;
    }
    let ValueShape::Result(ok_shape, _) = call.result.as_ref()? else {
        return None;
    };
    let ValueShape::Option(term_shape) = ok_shape.as_ref() else {
        return None;
    };
    let ValueShape::Enum { variants, .. } = term_shape.as_ref() else {
        return None;
    };
    let (_, Some(ValueShape::Vector(heap_term_shape))) = variants.get(9)? else {
        return None;
    };
    let key_words = [ctx.arg_slots[kr.start], ctx.arg_slots[kr.start + 1], ctx.arg_slots[kr.start + 2]];
    if key_words[0] == 6 && ctx.text_fast_handle == key_words[1] {
        ctx.sync_text_fast();
    }
    let (owner, reg) = ctx.table_registry?;
    let id = ctx.arg_slots[0];
    if !ctx.cached_table.as_ref().is_some_and(|s| s.id == id && !s.is_closed()) {
        ctx.cached_table = reg.clone_table_slot(id);
    }
    const DUMMY_SLOT: ColSlot = ColSlot::Fixed { slot: 0, kind: ScalarKind::U64 };
    let mut stack_slots = [DUMMY_SLOT; 16];
    let mut heap_slots = Vec::new();
    let (ncols, row_res): (usize, Result<Option<RowPayload>, String>) = {
        if let Some(slot) = ctx.cached_table.as_ref() {
            let crate::concurrent::Resource::Table(entry) = slot.value() else {
                return None;
            };
            let creator = slot.owner.load(std::sync::atomic::Ordering::Acquire);
            if !entry.check_access_fast(owner, creator, false) {
                return None;
            }
            if entry.ets_set().is_none() && entry.ets_ordered_set().is_none() {
                return None;
            }
            let schema = entry.ets_schema()?;
            if schema
                .cols
                .iter()
                .any(|c| matches!(c.slot, ColSlot::Var { kind: VarKind::Term, .. }))
            {
                return None;
            }
            let ncols = schema.cols.len();
            if ncols <= 16 {
                for (i, d) in schema.cols.iter().enumerate() {
                    stack_slots[i] = d.slot;
                }
            } else {
                heap_slots.extend(schema.cols.iter().map(|d| d.slot));
            }
            let res = fast_with_ets_key_from_term(ctx, schema, key_words, |k| {
                entry.ets_lookup_set_row(k).unwrap()
            })?;
            (ncols, res)
        } else {
            (0, Err("closed, foreign or incorrect shared resource handle".into()))
        }
    };
    match row_res {
        Ok(None) => Some(finish_result_opt_term_words(ctx, Ok(None))),
        Ok(Some(row)) => {
            let base_bytes = ncols.saturating_mul(32).saturating_add(48);
            if !super::map::check_mem(ctx, base_bytes) {
                return Some(FAULT_MEMORY as u8);
            }
            let heap_elem_shape_id = super::register_runtime_clone_plan(ctx, heap_term_shape);
            let Some(mut tuple_handles) = super::vec::try_alloc_words(ctx, ncols) else {
                return Some(FAULT_MEMORY as u8);
            };
            let slots_slice = if ncols <= 16 {
                &stack_slots[..ncols]
            } else {
                heap_slots.as_slice()
            };
            for &col_slot in slots_slice {
                let words = match col_slot {
                    ColSlot::Fixed { slot: fslot, .. } => {
                        match encode_ets_col_to_term_words(ctx, col_slot, row.fixed_at(fslot as usize), None)? {
                            Ok(w) => w,
                            Err(code) => return Some(code),
                        }
                    }
                    ColSlot::Var { slot: vslot, .. } => {
                        match encode_ets_col_to_term_words(ctx, col_slot, 0, Some(row.var_at(vslot as usize)))? {
                            Ok(w) => w,
                            Err(code) => return Some(code),
                        }
                    }
                };
                let Some(cell_h) = super::term_arena::push_term_node(ctx, ts_id, words) else {
                    return Some(FAULT_MEMORY as u8);
                };
                tuple_handles.push(cell_h);
            }
            let max_len = celc_mir::sum_layout::max_container_items().max(ncols);
            let row_vec_h = super::vec::push_vec(
                ctx,
                super::vec::JitVec {
                    elem_slots: 1,
                    elem_shape_id: heap_elem_shape_id,
                    max_len,
                    capacity: ncols,
                    data: super::vec::VecStorage::Owned(tuple_handles),
                },
            );
            Some(finish_result_opt_term_words(ctx, Ok(Some([9, row_vec_h, 0]))))
        }
        Err(e) => Some(finish_result_opt_term_words(ctx, Err(e))),
    }
}
