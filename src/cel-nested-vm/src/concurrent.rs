//! Local Actor resources. The registry belongs to the scheduler domain and
//! is independent of the Shared cell tracer. Never acquire an Actor lock here.
mod atomic;
pub(crate) use atomic::AtomicU64Op;
mod mutex;
pub(crate) use mutex::ActorMutex;
mod reclaim;
mod slot_dir;
pub(crate) mod ets_bridge;
mod table;

use crate::{scheduled_actor::Effect, Fault};
use reclaim::ManagedTable;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::sync::OnceLock;
#[repr(align(64))]
struct CachePadded<T>(T);
impl<T> CachePadded<T> {
    fn new(v: T) -> Self { Self(v) }
}
impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    fn deref(&self) -> &T { &self.0 }
}
use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering},
    Arc, Mutex, RwLock, Weak,
};
use celc_mir::sum_layout::{Value, ValueShape};

const MAX_RESOURCES: usize = 1_048_576;
const MAX_TABLE_NAME_BYTES: usize = 128;

const ACCESS_PUBLIC: u8 = 0;
const ACCESS_PROTECTED: u8 = 1;
const ACCESS_PRIVATE: u8 = 2;

fn is_table_module(module: &str) -> bool {
    matches!(
        module,
        "table" | "ordered_set_table" | "bag_table" | "duplicate_bag_table" | "zset_table" | "cache_table" | "ets"
    )
}

pub(crate) struct TableEntry {
    table: ManagedTable,
    access: AtomicU8,
}

impl TableEntry {
    fn new(table: ManagedTable) -> Self {
        Self {
            table,
            access: AtomicU8::new(ACCESS_PUBLIC),
        }
    }

    fn set_access(&self, mode: &str) -> Result<(), String> {
        let code = match mode {
            "public" => ACCESS_PUBLIC,
            "protected" => ACCESS_PROTECTED,
            "private" => ACCESS_PRIVATE,
            _ => return Err("table access must be \"public\", \"protected\", or \"private\"".into()),
        };
        self.access.store(code, Ordering::Release);
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn ets_set(&self) -> Option<&cel_table::ets::EtsSet> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some(t),
            _ => None,
        }
    }

    #[inline(always)]
    pub(crate) fn ets_ordered_set(&self) -> Option<&cel_table::ets::EtsOrderedSet> {
        match &self.table {
            reclaim::ManagedTable::EtsOrderedSet(t) => Some(t),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_schema(&self) -> Option<&cel_table::ets::RowSchema> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some(t.schema()),
            reclaim::ManagedTable::EtsOrderedSet(t) => Some(t.schema()),
            reclaim::ManagedTable::EtsBag(t) => Some(t.schema()),
            reclaim::ManagedTable::EtsDuplicateBag(t) => Some(t.schema()),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_insert_row(&self, row: cel_table::ets::RowPayload, if_absent: bool) -> Option<bool> {
        Some(match (&self.table, if_absent) {
            (reclaim::ManagedTable::EtsSet(t), false) => t.insert(row),
            (reclaim::ManagedTable::EtsSet(t), true) => t.insert_new(row),
            (reclaim::ManagedTable::EtsOrderedSet(t), false) => t.insert(row),
            (reclaim::ManagedTable::EtsOrderedSet(t), true) => t.insert_new(row),
            (reclaim::ManagedTable::EtsBag(t), false) => t.insert(row),
            (reclaim::ManagedTable::EtsBag(t), true) => t.insert_new(row),
            (reclaim::ManagedTable::EtsDuplicateBag(t), false) => t.insert(row),
            (reclaim::ManagedTable::EtsDuplicateBag(t), true) => t.insert_new(row),
            _ => return None,
        })
    }

    #[inline]
    pub(crate) fn ets_lookup_set_row(
        &self,
        key: cel_table::ets::KeyRef<'_>,
    ) -> Option<Result<Option<cel_table::ets::RowPayload>, String>> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some(t.lookup(key).map_err(ets_bridge::err_msg)),
            reclaim::ManagedTable::EtsOrderedSet(t) => Some(Ok(t.lookup(key))),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_lookup_set_element(
        &self,
        key: cel_table::ets::KeyRef<'_>,
        col: usize,
    ) -> Option<Result<Option<cel_table::ets::CellValue>, String>> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some(t.lookup_element(key, col).map_err(ets_bridge::err_msg)),
            reclaim::ManagedTable::EtsOrderedSet(t) => Some(t.lookup_element(key, col).map_err(ets_bridge::err_msg)),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_update_set_element(
        &self,
        key: cel_table::ets::KeyRef<'_>,
        col: usize,
        cell: cel_table::ets::CellValue,
    ) -> Option<Result<bool, String>> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some(t.update_element(key, col, cell).map_err(ets_bridge::err_msg)),
            reclaim::ManagedTable::EtsOrderedSet(t) => Some(t.update_element(key, col, cell).map_err(ets_bridge::err_msg)),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_member_key(&self, key: cel_table::ets::KeyRef<'_>) -> Option<Result<bool, String>> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some(t.member(key).map_err(ets_bridge::err_msg)),
            reclaim::ManagedTable::EtsOrderedSet(t) => Some(Ok(t.member(key))),
            reclaim::ManagedTable::EtsBag(t) => Some(t.member(key).map_err(ets_bridge::err_msg)),
            reclaim::ManagedTable::EtsDuplicateBag(t) => Some(t.member(key).map_err(ets_bridge::err_msg)),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_delete_key(&self, key: cel_table::ets::KeyRef<'_>) -> Option<Result<bool, String>> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some(t.delete(key).map_err(ets_bridge::err_msg)),
            reclaim::ManagedTable::EtsOrderedSet(t) => Some(Ok(t.delete(key))),
            reclaim::ManagedTable::EtsBag(t) => Some(t.delete(key).map(|n| n > 0).map_err(ets_bridge::err_msg)),
            reclaim::ManagedTable::EtsDuplicateBag(t) => Some(t.delete(key).map(|n| n > 0).map_err(ets_bridge::err_msg)),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_delete_obj(&self, row: &cel_table::ets::RowPayload) -> Option<bool> {
        Some(match &self.table {
            reclaim::ManagedTable::EtsSet(t) => t.delete_object(row),
            reclaim::ManagedTable::EtsOrderedSet(t) => t.delete_object(row),
            reclaim::ManagedTable::EtsBag(t) => t.delete_object(row),
            reclaim::ManagedTable::EtsDuplicateBag(t) => t.delete_object(row) > 0,
            _ => return None,
        })
    }

    #[inline]
    pub(crate) fn ets_tab2list(
        &self,
    ) -> Option<(&cel_table::ets::RowSchema, Vec<cel_table::ets::RowPayload>)> {
        match &self.table {
            reclaim::ManagedTable::EtsSet(t) => Some((t.schema(), t.tab2list())),
            reclaim::ManagedTable::EtsOrderedSet(t) => Some((t.schema(), t.tab2list())),
            reclaim::ManagedTable::EtsBag(t) => Some((t.schema(), t.tab2list())),
            reclaim::ManagedTable::EtsDuplicateBag(t) => Some((t.schema(), t.tab2list())),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn ets_select_page(
        &self,
        filter_spec: &str,
        limit: usize,
        cursor: u64,
    ) -> Option<Result<(&cel_table::ets::RowSchema, cel_table::ets::SelectPage), String>> {
        let schema = match &self.table {
            reclaim::ManagedTable::EtsSet(t) => t.schema(),
            reclaim::ManagedTable::EtsOrderedSet(t) => t.schema(),
            reclaim::ManagedTable::EtsBag(t) => t.schema(),
            reclaim::ManagedTable::EtsDuplicateBag(t) => t.schema(),
            _ => return None,
        };
        let filter = match ets_bridge::parse_row_filter(schema, filter_spec) {
            Ok(f) => f,
            Err(e) => return Some(Err(e)),
        };
        let page = match &self.table {
            reclaim::ManagedTable::EtsSet(t) => t.select_page(&filter, limit, cursor),
            reclaim::ManagedTable::EtsOrderedSet(t) => t.select_page(&filter, limit, cursor),
            reclaim::ManagedTable::EtsBag(t) => t.select_page(&filter, limit, cursor),
            reclaim::ManagedTable::EtsDuplicateBag(t) => t.select_page(&filter, limit, cursor),
            _ => unreachable!(),
        };
        Some(Ok((schema, page)))
    }

    #[inline(always)]
    pub(crate) fn check_access_fast(&self, caller: u64, creator: u64, is_write: bool) -> bool {
        if caller == creator {
            return true;
        }
        match self.access.load(Ordering::Acquire) {
            ACCESS_PUBLIC => true,
            ACCESS_PROTECTED => !is_write,
            _ => false,
        }
    }

    fn check_access(&self, caller: u64, creator: u64, is_write: bool) -> Result<(), String> {
        if caller == creator {
            return Ok(());
        }
        match self.access.load(Ordering::Acquire) {
            ACCESS_PUBLIC => Ok(()),
            ACCESS_PROTECTED if !is_write => Ok(()),
            ACCESS_PROTECTED => Err("protected table allows writes only from its owner".into()),
            _ => Err("private table allows access only from its owner".into()),
        }
    }
}

pub(crate) enum Resource {
    Table(Box<TableEntry>),
    Atomic(atomic::Atomic),
    Mutex(Arc<mutex::ActorMutex>),
}
impl Resource {
    fn module(&self) -> &'static str {
        match self {
            Self::Table(entry) => entry.table.module(),
            Self::Atomic(_) => "atomic",
            Self::Mutex(_) => "mutex",
        }
    }
    fn limits(&self) -> (usize, usize) {
        match self {
            Self::Table(entry) => entry.table.reservations(),
            _ => (0, 0),
        }
    }
    fn close(&self) {
        if let Self::Mutex(lock) = self {
            lock.close();
        }
    }
}
fn registry_shard_count() -> usize {
    let workers = cel_memory::topology::scheduler_count();
    if workers <= 1 {
        1
    } else {
        cel_memory::topology::shards_for_workers(workers, 2, 8)
    }
}

#[inline]
fn hash_name_shard(name: &str, mask: usize) -> usize {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in name.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    ((h >> 32) ^ h) as usize & mask
}

#[inline]
fn hash_id_shard(id: u64, mask: usize) -> usize {
    ((id >> 20) ^ id) as usize & mask
}

#[derive(Default)]
struct SlotQuota {
    free_slots: Vec<usize>,
    next_fresh_slot: usize,
    rows: u128,
    bytes: u128,
}

#[derive(Default)]
struct ResourceQuotas {
    reserved: AtomicUsize,
    table_count: AtomicUsize,
    atomic_count: AtomicUsize,
    mutex_count: AtomicUsize,
    named_tables: AtomicUsize,
    active_heirs: AtomicUsize,
    slots: Mutex<SlotQuota>,
}

impl ResourceQuotas {
    fn release(&self, count: usize, (rows, bytes): (u128, u128)) {
        if count > 0 {
            self.reserved.fetch_sub(count, Ordering::AcqRel);
        }
        if rows != 0 || bytes != 0 {
            let mut q = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            q.rows -= rows;
            q.bytes -= bytes;
        }
    }
    fn snapshot_quotas(&self) -> (usize, u128, u128) {
        let q = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        (self.reserved.load(Ordering::Acquire), q.rows, q.bytes)
    }
}

#[derive(Default)]
struct EntryShard {
    entries: HashMap<u64, (u64, usize)>,
    table_ids: BTreeSet<u64>,
    heirs: HashMap<u64, u64>,
    by_id_name: HashMap<u64, String>,
}

#[derive(Default)]
struct OwnerShard {
    by_owner: HashMap<u64, HashSet<u64>>,
    known_live_actors: HashSet<u64>,
    by_heir: HashMap<u64, HashSet<u64>>,
}

#[derive(Default)]
struct NameShard {
    names: HashMap<String, u64>,
}

pub(crate) type TableSlot = Arc<slot_dir::SlotEntry<Resource>>;

const PTERM_SHARDS: usize = 256;
const PTERM_SHARD_SHIFT: u32 = 56;

#[derive(Clone, Default)]
struct ConstantShard {
    values: cel_table::hashbrown::HashTable<(cel_table::SmallBytes, cel_table::SmallBytes)>,
}

struct LogHandler { minimum: u64, kind: u64, handle: u64 }

/// W3-04: Sharded local Actor resource registry.
/// Strict lock hierarchy (never invert):
///   1. `entry_shards[hash_id_shard(id)]`
///   2. `owner_shards[owner & shard_mask]` (ascending index if two needed)
///   3. `name_shards[hash_name_shard(name)]` (ascending index if two needed)
///   4. `quotas.slots`
pub(crate) struct Registry {
    /// Lock-free wait-free readers via 256-sharded `ArcSwap` (#32); mutations serialize on `constants_write`
    /// and copy-on-write only the touched 1/256 shard while maintaining O(1) global `pterm_len`/`pterm_bytes`.
    constants_hasher: cel_table::FastBuildHasher,
    constants: Box<[arc_swap::ArcSwap<ConstantShard>; PTERM_SHARDS]>,
    constants_write: Mutex<()>,
    pterm_len: AtomicUsize,
    pterm_bytes: AtomicUsize,
    log_handlers: RwLock<std::collections::BTreeMap<String, LogHandler>>,
    entry_shards: Box<[CachePadded<RwLock<EntryShard>>]>,
    owner_shards: Box<[CachePadded<RwLock<OwnerShard>>]>,
    name_shards: Box<[CachePadded<RwLock<NameShard>>]>,
    shard_mask: usize,
    quotas: Arc<ResourceQuotas>,
    slots: slot_dir::SlotDirectory<Resource>,
    waiters: mutex::Waiters,
    reclaimer: Arc<reclaim::Reclaimer>,
}

impl Default for Registry {
    fn default() -> Self {
        let n = registry_shard_count();
        let make_entries = || (0..n).map(|_| CachePadded::new(RwLock::new(EntryShard::default()))).collect::<Vec<_>>().into_boxed_slice();
        let make_owners = || (0..n).map(|_| CachePadded::new(RwLock::new(OwnerShard::default()))).collect::<Vec<_>>().into_boxed_slice();
        let make_names = || (0..n).map(|_| CachePadded::new(RwLock::new(NameShard::default()))).collect::<Vec<_>>().into_boxed_slice();
        let empty_pterm = Arc::new(ConstantShard::default());
        let constants = Box::new(std::array::from_fn(|_| {
            arc_swap::ArcSwap::new(Arc::clone(&empty_pterm))
        }));
        Self {
            constants_hasher: cel_table::FastBuildHasher::new(),
            constants,
            constants_write: Mutex::new(()),
            pterm_len: AtomicUsize::new(0),
            pterm_bytes: AtomicUsize::new(0),
            log_handlers: RwLock::default(),
            entry_shards: make_entries(),
            owner_shards: make_owners(),
            name_shards: make_names(),
            shard_mask: n - 1,
            quotas: Arc::new(ResourceQuotas::default()),
            slots: slot_dir::SlotDirectory::default(),
            waiters: mutex::Waiters::default(),
            reclaimer: Arc::new(reclaim::Reclaimer::default()),
        }
    }
}


pub(crate) enum Action {
    Reply(Value),
    Wait,
}

fn is_binary_pair(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::Struct { fields, .. }
            if shape.is_tuple()
                && fields.len() == 2
                && fields[0].1 == ValueShape::Binary
                && fields[1].1 == ValueShape::Binary
    )
}

/// MEM-16: Unified memory attribution snapshot across all live shared tables
/// and concurrency resources in an Actor runtime domain. Zero hot-path overhead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableMemoryAttribution {
    pub table_count: usize,
    pub atomic_count: usize,
    pub mutex_count: usize,
    pub named_tables: usize,
    pub active_heirs: usize,
    pub live_entries: usize,
    pub live_bytes: usize,
    pub reserved_entries: usize,
    pub reserved_bytes: usize,
    pub set_bytes: usize,
    pub ordered_set_bytes: usize,
    pub bag_bytes: usize,
    pub duplicate_bag_bytes: usize,
    pub zset_bytes: usize,
    pub cache_bytes: usize,
    pub estimated_overhead_bytes: usize,
    pub pending_reclaim_tables: usize,
}

/// Check the declared effect reply before an operation can mutate shared state.
pub(crate) fn is_term_shape(shape: &ValueShape) -> bool {
    matches!(
        shape,
        ValueShape::Enum { name, variants }
            if (name == "Term" || name.ends_with("__Term") || name.ends_with("_4_Term")) && variants.len() >= 11
    )
}

fn pg_identity() -> ValueShape { ValueShape::tuple([ValueShape::HeapText,ValueShape::U64,ValueShape::U64]) }
pub(crate) fn accepts(output: &str, shape: Option<&ValueShape>) -> bool {
    use ValueShape as S;
    let Some(S::Result(ok, err)) = shape else {
        return matches!(output, "Option<Term>" | "Vec<Term>" | "Option<{u64, Term}>" | "{Vec<Term>, Option<u64>}");
    };
    if **err != S::HeapText {
        return false;
    }
    match (output, ok.as_ref()) {
        ("Vec<{u64,u64}>", S::Vector(s)) => **s == S::tuple([S::U64, S::U64]),
        ("Vec<u64>",S::Vector(s))=>**s==S::U64,
        ("Vec<String>",S::Vector(s))=>**s==S::HeapText,
        ("{String,u64,u64}",s) => *s==pg_identity(),
        ("Vec<{String,u64,u64}>",S::Vector(s))=>**s==pg_identity(),
        ("{u64,Vec<{String,u64,u64}>}",s)=>*s==S::tuple([S::U64,S::Vector(Box::new(pg_identity()))]),
        ("{u64,Vec<{String,Vec<{String,u64,u64}>}>}",s)=>*s==S::tuple([S::U64,S::Vector(Box::new(S::tuple([S::HeapText,S::Vector(Box::new(pg_identity()))])))]),
        ("Option<{String,String,{String,u64,u64},u64}>",S::Option(s))=>**s==S::tuple([S::HeapText,S::HeapText,pg_identity(),S::U64]),
        ("String", S::HeapText) => true,
        ("{u64,u64}" | "{u64, u64}", shape) => *shape==S::tuple([S::U64,S::U64]),
        ("Vec<{u64,u64,String}>", S::Vector(item)) => **item==S::tuple([S::U64,S::U64,S::HeapText]),
        ("u64", S::U64) | ("bool", S::Bool) | ("i64", S::I64) => true,
        ("f64", S::Float(celc_mir::sum_layout::FloatKind::F64)) => true,
        ("Option<f64>", S::Option(s)) => {
            matches!(s.as_ref(), S::Float(celc_mir::sum_layout::FloatKind::F64))
        }
        ("Vec<{Binary,f64}>" | "Vec<{Binary, f64}>", S::Vector(s)) => matches!(
            s.as_ref(),
            S::Struct { fields, .. }
                if s.is_tuple()
                    && fields.len() == 2
                    && fields[0].1 == S::Binary
                    && matches!(fields[1].1, S::Float(celc_mir::sum_layout::FloatKind::F64))
        ),
        ("{u64,u64,u64,u64}", S::Struct { fields, .. }) => {
            ok.is_tuple() && fields.len() == 4 && fields.iter().all(|(_, f)| *f == S::U64)
        }
        ("Option<u64>", S::Option(s)) => **s == S::U64,
        ("Option<Binary>", S::Option(s)) => **s == S::Binary,
        ("Option<i64>", S::Option(s)) => **s == S::I64,
        ("Vec<Binary>", S::Vector(s)) => **s == S::Binary,
        ("Vec<Option<Binary>>", S::Vector(s)) => {
            matches!(s.as_ref(), S::Option(item) if **item == S::Binary)
        }
        ("Option<{u64, Binary}>", S::Option(s)) => matches!(s.as_ref(), S::Struct{fields,..}
            if s.is_tuple() && fields.len()==2 && fields[0].1==S::U64 && fields[1].1==S::Binary),
        ("Option<{Binary, Binary}>", S::Option(s)) => is_binary_pair(s),
        ("Vec<{Binary, Binary}>", S::Vector(s)) => is_binary_pair(s),
        ("{u64, Vec<{Binary, Binary}>}", S::Struct { fields, .. }) => {
            ok.is_tuple()
                && fields.len() == 2
                && fields[0].1 == S::U64
                && matches!(&fields[1].1, S::Vector(item) if is_binary_pair(item))
        }
        ("Option<Term>", S::Option(s)) => is_term_shape(s),
        ("Vec<Term>", S::Vector(s)) => is_term_shape(s),
        ("Option<{u64, Term}>", S::Option(s)) => matches!(
            s.as_ref(),
            S::Struct { fields, .. }
                if s.is_tuple()
                    && fields.len() == 2
                    && fields[0].1 == S::U64
                    && is_term_shape(&fields[1].1)
        ),
        ("{Vec<Term>, Option<u64>}", S::Struct { fields, .. }) => {
            ok.is_tuple()
                && fields.len() == 2
                && matches!(&fields[0].1, S::Vector(item) if is_term_shape(item))
                && matches!(&fields[1].1, S::Option(cur) if **cur == S::U64)
        }
        _ => false,
    }
}

impl Registry {
    #[inline]
    fn entry_shard(&self, id: u64) -> &RwLock<EntryShard> {
        &self.entry_shards[hash_id_shard(id, self.shard_mask)]
    }
    #[inline]
    fn owner_shard(&self, owner: u64) -> &RwLock<OwnerShard> {
        &self.owner_shards[(owner as usize) & self.shard_mask]
    }
    #[inline]
    fn name_shard(&self, name: &str) -> &RwLock<NameShard> {
        &self.name_shards[hash_name_shard(name, self.shard_mask)]
    }
    fn lookup_name(&self, module: &str, name: &str) -> Option<u64> {
        let shard = self.name_shard(name).read().unwrap_or_else(|e| e.into_inner());
        shard.names.get(name).copied().filter(|id| {
            self.slots
                .read(*id)
                .is_some_and(|e| e.value().module() == module)
        })
    }
    fn remove_name_entry(&self, name: &str, id: u64) {
        let mut shard = self.name_shard(name).write().unwrap_or_else(|e| e.into_inner());
        if shard.names.get(name) == Some(&id) {
            shard.names.remove(name);
            self.quotas.named_tables.fetch_sub(1, Ordering::Relaxed);
        }
    }
    fn remove_by_heir(&self, heir: u64, table_id: u64) {
        let mut oshard = self.owner_shard(heir).write().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = oshard.by_heir.get_mut(&heir) {
            set.remove(&table_id);
            if set.is_empty() {
                oshard.by_heir.remove(&heir);
            }
        }
    }

    fn prepare_reclaimer_with(
        quotas: &Arc<ResourceQuotas>,
        reclaimer: &reclaim::Reclaimer,
    ) -> Result<(), String> {
        let quotas = Arc::clone(quotas);
        reclaimer.prepare(move |count, limits| quotas.release(count, limits))
    }

    fn dispose_tables_with(
        quotas: &Arc<ResourceQuotas>,
        reclaimer: &reclaim::Reclaimer,
        mut tables: reclaim::Tables,
    ) {
        if tables.offload() && Self::prepare_reclaimer_with(quotas, reclaimer).is_ok() {
            tables = match reclaimer.submit(tables) {
                Ok(()) => return,
                Err(tables) => tables,
            }
        }
        // If the thread cannot start or the service is already shutting down,
        // destroy synchronously so no allocations or reservations leak.
        let (count, limits) = tables.destroy();
        quotas.release(count, limits);
    }

    fn dispose_resource_with(
        quotas: &Arc<ResourceQuotas>,
        reclaimer: &reclaim::Reclaimer,
        resource: Resource,
    ) {
        match resource {
            Resource::Table(entry) => {
                Self::dispose_tables_with(
                    quotas,
                    reclaimer,
                    reclaim::Tables::One(Box::new(entry.table)),
                );
            }
            resource => {
                drop(resource);
                quotas.release(1, (0, 0));
            }
        }
    }

    /// MEM-16 + W3-04: Collect live memory attribution across all tables and
    /// resources using atomic resource counters and per-shard table_ids scans
    /// (skipping atomics/mutexes and never holding a global registry lock).
    #[inline]
    pub(crate) fn live_atomic_count(&self) -> usize {
        self.quotas.atomic_count.load(Ordering::Relaxed)
    }

    pub fn memory_attribution(&self) -> TableMemoryAttribution {
        let (_, rows, bytes) = self.quotas.snapshot_quotas();
        let mut out = TableMemoryAttribution {
            atomic_count: self.quotas.atomic_count.load(Ordering::Relaxed),
            mutex_count: self.quotas.mutex_count.load(Ordering::Relaxed),
            named_tables: self.quotas.named_tables.load(Ordering::Relaxed),
            active_heirs: self.quotas.active_heirs.load(Ordering::Relaxed),
            reserved_entries: usize::try_from(rows).unwrap_or(usize::MAX),
            reserved_bytes: usize::try_from(bytes).unwrap_or(usize::MAX),
            pending_reclaim_tables: self.reclaimer.pending_tables(),
            ..TableMemoryAttribution::default()
        };
        for shard in self.entry_shards.iter() {
            let guard = shard.read().unwrap_or_else(|e| e.into_inner());
            for &id in &guard.table_ids {
                let Some(slot_entry) = self.slots.read(id) else {
                    continue;
                };
                if let Resource::Table(entry) = slot_entry.value() {
                    out.table_count += 1;
                    let (entries, tbytes) = entry.table.live_usage();
                    out.live_entries = out.live_entries.saturating_add(entries);
                    out.live_bytes = out.live_bytes.saturating_add(tbytes);
                    out.estimated_overhead_bytes = out
                        .estimated_overhead_bytes
                        .saturating_add(entry.table.estimated_overhead_bytes());
                    match entry.table.module() {
                        "table" => out.set_bytes = out.set_bytes.saturating_add(tbytes),
                        "ordered_set_table" => {
                            out.ordered_set_bytes = out.ordered_set_bytes.saturating_add(tbytes)
                        }
                        "bag_table" => out.bag_bytes = out.bag_bytes.saturating_add(tbytes),
                        "duplicate_bag_table" => {
                            out.duplicate_bag_bytes = out.duplicate_bag_bytes.saturating_add(tbytes)
                        }
                        "zset_table" => out.zset_bytes = out.zset_bytes.saturating_add(tbytes),
                        "cache_table" => out.cache_bytes = out.cache_bytes.saturating_add(tbytes),
                        _ => {}
                    }
                }
            }
        }
        out
    }
    fn insert(&self, owner: u64, resource: Resource) -> Result<Value, String> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        static NAMESPACE: OnceLock<u64> = OnceLock::new();
        if matches!(&resource, Resource::Table(entry) if reclaim::prepare_for(&entry.table)) {
            self.prepare_reclaimer()?;
        }
        let (rows, bytes) = resource.limits();
        let slot_idx = {
            let mut q = self.quotas.slots.lock().unwrap_or_else(|e| e.into_inner());
            if self.quotas.reserved.load(Ordering::Acquire) >= MAX_RESOURCES {
                return Err("Actor group shared resource limit reached".into());
            }
            let idx = if let Some(reused) = q.free_slots.pop() {
                reused
            } else if q.next_fresh_slot < MAX_RESOURCES {
                let idx = q.next_fresh_slot;
                q.next_fresh_slot += 1;
                idx
            } else {
                return Err("Actor group shared resource limit reached".into());
            };
            self.quotas.reserved.fetch_add(1, Ordering::AcqRel);
            q.rows += rows as u128;
            q.bytes += bytes as u128;
            idx
        };
        // Randomize the starting namespace across process restarts. The odd
        // multiplier permutes the nonzero generation tags in their actual
        // bit width, so reuse of a slot can never reinstate an old handle.
        let stride =
            NAMESPACE.get_or_init(|| RandomState::new().hash_one("cel local resources") | 1);
        let gen_tag = match NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n <= slot_dir::MAX_GENERATION).then(|| n + 1)
        }) {
            Ok(n) => n.wrapping_mul(*stride) & slot_dir::MAX_GENERATION,
            Err(_) => {
                let mut q = self.quotas.slots.lock().unwrap_or_else(|e| e.into_inner());
                q.free_slots.push(slot_idx);
                q.rows -= rows as u128;
                q.bytes -= bytes as u128;
                self.quotas.reserved.fetch_sub(1, Ordering::AcqRel);
                return Err("shared resource identities exhausted".into());
            }
        };
        let id = slot_dir::encode_handle(slot_idx, gen_tag);
        let kind = match &resource {
            Resource::Table(_) => 0u8,
            Resource::Atomic(_) => 1u8,
            Resource::Mutex(_) => 2u8,
        };
        self.slots.install(slot_idx, id, owner, resource);
        match kind {
            0 => { self.quotas.table_count.fetch_add(1, Ordering::Relaxed); }
            1 => { self.quotas.atomic_count.fetch_add(1, Ordering::Relaxed); }
            _ => { self.quotas.mutex_count.fetch_add(1, Ordering::Relaxed); }
        }
        {
            let mut eshard = self.entry_shard(id).write().unwrap_or_else(|e| e.into_inner());
            if kind == 0 {
                eshard.table_ids.insert(id);
            }
            eshard.entries.insert(id, (owner, slot_idx));
        }
        {
            let mut oshard = self.owner_shard(owner).write().unwrap_or_else(|e| e.into_inner());
            oshard.by_owner.entry(owner).or_default().insert(id);
            oshard.known_live_actors.insert(owner);
        }
        Ok(Value::U64(id))
    }
    fn remove(&self, owner: u64, module: &str, id: u64) -> Result<Value, String> {
        let (slot_idx, old_name, old_heir, kind, detached) = {
            let mut eshard = self.entry_shard(id).write().unwrap_or_else(|e| e.into_inner());
            let Some(&(creator, slot_idx)) = eshard.entries.get(&id) else {
                return Ok(Value::Bool(false));
            };
            let kind = {
                let entry = self
                    .slots
                    .read(id)
                    .expect("indexed slot present in directory");
                if entry.value().module() != module || creator != owner {
                    return Err("only the owner can close a matching resource".into());
                }
                match entry.value() {
                    Resource::Table(_) => 0u8,
                    Resource::Atomic(_) => 1u8,
                    Resource::Mutex(_) => 2u8,
                }
            };
            eshard.entries.remove(&id).unwrap();
            eshard.table_ids.remove(&id);
            let old_name = eshard.by_id_name.remove(&id);
            let old_heir = eshard.heirs.remove(&id);
            if old_heir.is_some() {
                self.quotas.active_heirs.fetch_sub(1, Ordering::Relaxed);
            }
            let detached = self.slots.detach_slot(slot_idx, id);
            (slot_idx, old_name, old_heir, kind, detached)
        };
        match kind {
            0 => { self.quotas.table_count.fetch_sub(1, Ordering::Relaxed); }
            1 => { self.quotas.atomic_count.fetch_sub(1, Ordering::Relaxed); }
            _ => { self.quotas.mutex_count.fetch_sub(1, Ordering::Relaxed); }
        }
        {
            let mut oshard = self.owner_shard(owner).write().unwrap_or_else(|e| e.into_inner());
            if let Some(handles) = oshard.by_owner.get_mut(&owner) {
                handles.remove(&id);
                if handles.is_empty() {
                    oshard.by_owner.remove(&owner);
                }
            }
        }
        if let Some(heir) = old_heir {
            self.remove_by_heir(heir, id);
        }
        if let Some(name) = old_name {
            self.remove_name_entry(&name, id);
        }
        {
            let mut q = self.quotas.slots.lock().unwrap_or_else(|e| e.into_inner());
            q.free_slots.push(slot_idx);
        }
        if let Some(resource) = self.take_or_dispose(detached) {
            Self::dispose_resource_with(&self.quotas, &self.reclaimer, resource);
        }
        Ok(Value::Bool(true))
    }
    // Notify waiters as part of logical close, outside the index lock. The
    // reservation stays charged until the last reader and table storage are gone.
    fn take_or_dispose(&self, entry: Arc<slot_dir::SlotEntry<Resource>>) -> Option<Resource> {
        entry.value().close();
        let quotas = Arc::clone(&self.quotas);
        let reclaimer = Arc::clone(&self.reclaimer);
        self.slots.retire_detached(entry, move |res| {
            Self::dispose_resource_with(&quotas, &reclaimer, res);
        })
    }
    #[inline(always)]
    pub(crate) fn has_live_resources(&self) -> bool {
        self.quotas.reserved.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn retire(&self, owner: u64) {
        let (pending_heirs, handles) = {
            let mut oshard = self.owner_shard(owner).write().unwrap_or_else(|e| e.into_inner());
            oshard.known_live_actors.remove(&owner);
            let pending_heirs = oshard.by_heir.remove(&owner);
            let handles = oshard.by_owner.remove(&owner);
            (pending_heirs, handles)
        };
        // If this exiting actor was designated as an heir for any live tables,
        // clear those heir designations so they never transfer to a dead actor.
        if let Some(pending_heirs) = pending_heirs {
            for table_id in pending_heirs {
                let mut eshard = self.entry_shard(table_id).write().unwrap_or_else(|e| e.into_inner());
                if eshard.heirs.get(&table_id) == Some(&owner) {
                    eshard.heirs.remove(&table_id);
                    self.quotas.active_heirs.fetch_sub(1, Ordering::Relaxed);
                }
            }
        }
        let Some(handles) = handles else {
            return;
        };
        let mut detached = Vec::with_capacity(handles.len());
        let mut freed_slots = Vec::new();
        for id in handles {
            let mut eshard = self.entry_shard(id).write().unwrap_or_else(|e| e.into_inner());
            let Some(&(creator, slot_idx)) = eshard.entries.get(&id) else {
                continue;
            };
            if creator != owner {
                // Ownership was concurrently transferred via give_away.
                continue;
            }
            if let Some(heir) = eshard.heirs.remove(&id) {
                self.quotas.active_heirs.fetch_sub(1, Ordering::Relaxed);
                if heir != owner {
                    // Lock order: Level 1 (entry_shard) -> Level 2 (owner_shard[heir]).
                    let mut heir_shard = self.owner_shard(heir).write().unwrap_or_else(|e| e.into_inner());
                    if let Some(set) = heir_shard.by_heir.get_mut(&heir) {
                        set.remove(&id);
                        if set.is_empty() {
                            heir_shard.by_heir.remove(&heir);
                        }
                    }
                    if heir_shard.known_live_actors.contains(&heir) {
                        eshard.entries.get_mut(&id).unwrap().0 = heir;
                        self.slots.update_owner(id, heir);
                        heir_shard.by_owner.entry(heir).or_default().insert(id);
                        continue;
                    }
                }
            }
            eshard.entries.remove(&id).unwrap();
            eshard.table_ids.remove(&id);
            let old_name = eshard.by_id_name.remove(&id);
            let entry = self.slots.detach_slot(slot_idx, id);
            match entry.value() {
                Resource::Table(_) => { self.quotas.table_count.fetch_sub(1, Ordering::Relaxed); }
                Resource::Atomic(_) => { self.quotas.atomic_count.fetch_sub(1, Ordering::Relaxed); }
                Resource::Mutex(_) => { self.quotas.mutex_count.fetch_sub(1, Ordering::Relaxed); }
            }
            drop(eshard);
            if let Some(name) = old_name {
                self.remove_name_entry(&name, id);
            }
            freed_slots.push(slot_idx);
            detached.push(entry);
        }
        if !freed_slots.is_empty() {
            let mut q = self.quotas.slots.lock().unwrap_or_else(|e| e.into_inner());
            q.free_slots.extend(freed_slots);
        }
        let mut other = Vec::new();
        let mut tables = Vec::new();
        for entry in detached {
            if let Some(resource) = self.take_or_dispose(entry) {
                match resource {
                    Resource::Table(entry) => tables.push(entry.table),
                    resource => other.push(resource),
                }
            }
        }
        if !other.is_empty() {
            let count = other.len();
            drop(other);
            self.quotas.release(count, (0, 0));
        }
        if !tables.is_empty() {
            self.dispose_tables(reclaim::Tables::Batch(tables));
        }
    }
    fn prepare_reclaimer(&self) -> Result<(), String> {
        Self::prepare_reclaimer_with(&self.quotas, &self.reclaimer)
    }
    fn dispose_tables(&self, tables: reclaim::Tables) {
        Self::dispose_tables_with(&self.quotas, &self.reclaimer, tables);
    }
    pub(crate) fn finish(&self) {
        self.slots.drain_all();
        self.reclaimer.finish();
    }
    /// Returns a consistent table page across all shards, or `None` if any shard is
    /// currently write-locked after retries (avoiding silently omitted rows during pagination).
    pub(crate) fn observer_tables(&self, after:Option<u64>, limit:usize) -> Option<(usize,Vec<crate::scheduled_actor::observer::TableInfo>)> {
        use std::ops::Bound::{Excluded,Unbounded};
        let mut total = 0usize;
        let mut candidates: Vec<(u64, u64, Option<String>)> = Vec::new();
        for shard in self.entry_shards.iter() {
            let mut guard = None;
            for attempt in 0..3 {
                if let Ok(g) = shard.try_read() {
                    guard = Some(g);
                    break;
                }
                if attempt == 0 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
            let state = guard?;
            total += state.table_ids.len();
            for &id in state.table_ids.range((after.map_or(Unbounded, Excluded), Unbounded)).take(limit) {
                if let Some(&(owner, _)) = state.entries.get(&id) {
                    candidates.push((id, owner, state.by_id_name.get(&id).cloned()));
                }
            }
        }
        candidates.sort_unstable_by_key(|(id, _, _)| *id);
        candidates.truncate(limit);
        let rows = candidates.into_iter().map(|(id, owner, name)| {
            let slot = self.slots.read(id)?;
            let Resource::Table(entry) = slot.value() else { return None };
            let (count, bytes) = match &entry.table {
                ManagedTable::OrderedSet(t) => t.try_usage()?,
                t => t.live_usage(),
            };
            let access_code = entry.access.load(Ordering::Acquire);
            Some(crate::scheduled_actor::observer::TableInfo {
                id,
                owner,
                name,
                kind: entry.table.module(),
                rows: count,
                bytes,
                limits: entry.table.limits(),
                access: match access_code {
                    ACCESS_PRIVATE => "private",
                    ACCESS_PROTECTED => "protected",
                    _ => "public",
                },
                browse: access_code != ACCESS_PRIVATE,
            })
        }).collect::<Option<Vec<_>>>()?;
        Some((total, rows))
    }
    #[allow(clippy::type_complexity)]
    pub(crate) fn observer_rows(&self,id:u64,cursor:u64,limit:usize,key:Option<&[u8]>)->Result<Option<(Option<u64>,Vec<cel_table::snapshots::RowPreview>)>, &'static str>{
        let Some(slot_entry)=self.slots.read(id) else{return Err("Table closed")};
        let Resource::Table(entry)=slot_entry.value() else{return Err("Table closed")};
        if entry.access.load(Ordering::Acquire)==ACCESS_PRIVATE{return Err("Private table");}
        Ok(match &entry.table{
            ManagedTable::Set(t)=>t.preview(cursor,limit),
            ManagedTable::Cache(t)=>t.preview(cursor,limit),
            ManagedTable::OrderedSet(t)=>t.preview(cursor,limit),
            ManagedTable::ZSet(t)=>t.preview(cursor,limit),
            ManagedTable::Bag(t)|ManagedTable::DuplicateBag(t)=>t.preview_key(key.ok_or("请选择要查看的键")?,cursor,limit),
            ManagedTable::EtsSet(_)|ManagedTable::EtsOrderedSet(_)|ManagedTable::EtsBag(_)|ManagedTable::EtsDuplicateBag(_)=>Some((None,Vec::new())),
        })
    }
    pub(crate) fn table_point(
        &self, owner: u64, scope: &Weak<AtomicBool>, point: &celc_async_mir::owned::TablePoint, args: &mut [Value],
        owns_resources: &mut bool, expected: Option<&ValueShape>,
    ) -> Result<Value, String> {
        if point.module == "persistent_term"
            || point.operation == "new"
            || point.operation.starts_with("new_")
            || point.operation == "close"
            || point.operation == "scan"
            || matches!(
                point.operation,
                "register_name" | "set_access" | "self_id" | "owner_id" | "set_heir" | "give_away"
            )
        {
            return match self.execute(owner, &Weak::new(), point.module, point.operation, args, owns_resources)? {
                Action::Reply(reply) => Ok(reply),
                _ => Err("unexpected wait in table_point".into()),
            };
        }
        if point.operation == "whereis" && is_table_module(point.module) {
            let [Value::Text(name)] = args else {
                return Err("whereis expects a table name string".into());
            };
            let found = self.lookup_name(point.module, name.as_str());
            return Ok(found.map_or(Value::None, |id| Value::Some(Box::new(Value::U64(id)))));
        }
        let Some((Value::U64(id), args)) = args.split_first_mut() else {
            return Err("expected a shared resource handle".into());
        };
        let Some(slot_entry) = self.slots.read(*id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        if slot_entry.value().module() != point.module {
            return Err("closed, foreign or incorrect shared resource handle".into());
        }
        match slot_entry.value() {
            Resource::Atomic(cell) => cell.execute(point.operation, args),
            Resource::Table(entry) => {
                let creator = slot_entry.owner.load(Ordering::Acquire);
                entry.check_access(owner, creator, table::is_write_op(point.module, point.operation))?;
                #[cfg(feature = "actor-profile")]
                let (reply, detached) = crate::perf::request::table(true, || {
                    table::execute(&entry.table, point.operation, args, expected)
                })?;
                #[cfg(not(feature = "actor-profile"))]
                let (reply, detached) = table::execute(&entry.table, point.operation, args, expected)?;
                drop(slot_entry);
                if let Some((count, payloads)) = detached {
                    if count > reclaim::INLINE_DETACHED_ENTRIES
                        && self.prepare_reclaimer().is_ok()
                    {
                        self.reclaimer.submit_detached(payloads);
                    } else {
                        drop(payloads);
                    }
                }
                Ok(reply)
            }
            Resource::Mutex(lock) => match (point.operation, args) {
                ("try_lock", []) => Ok(Value::Bool(lock.try_lock(scope, owner)?)),
                ("unlock", []) => Ok(Value::Bool(lock.unlock(scope)?)),
                ("holder", []) => Ok(lock.holder().map_or(Value::None, |id| Value::Some(Box::new(Value::U64(id))))),
                _ => Err("invalid mutex operation".into()),
            },
        }
    }

    #[inline]
    pub(crate) fn clone_table_slot(&self, id: u64) -> Option<TableSlot> {
        self.slots.clone_arc(id)
    }

    /// Wait-free slot lookup without cloning or dropping the underlying `Arc<SlotEntry>`.
    #[inline]
    pub(crate) fn with_table_slot<R>(
        &self,
        id: u64,
        f: impl FnOnce(&slot_dir::SlotEntry<Resource>) -> R,
    ) -> Option<R> {
        let entry = self.slots.read(id)?;
        if entry.is_closed() {
            return None;
        }
        Some(f(&entry))
    }

    #[inline]
    pub(crate) fn table_get_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        ordered: bool,
        key: &[u8],
    ) -> Result<Option<cel_table::SmallBytes>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let out = match (&entry.table, ordered) {
            (reclaim::ManagedTable::Set(t), false) => t.get(key).map(|s| s.bytes),
            (reclaim::ManagedTable::OrderedSet(t), true) => t.get(key).map(|s| s.bytes),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(out)
    }

    #[inline]
    pub(crate) fn table_get_len_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        ordered: bool,
        key: &[u8],
    ) -> Result<Option<u64>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let out = match (&entry.table, ordered) {
            (reclaim::ManagedTable::Set(t), false) => t.get_len(key).map(|n| n as u64),
            (reclaim::ManagedTable::OrderedSet(t), true) => t.get_len(key).map(|n| n as u64),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(out)
    }

    #[inline]
    pub(crate) fn table_get_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        ordered: bool,
        key: &[u8],
        little: bool,
    ) -> Result<Option<(u64, u64)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let out = match (&entry.table, ordered) {
            (reclaim::ManagedTable::Set(t), false) => t.get_u64(key, little).map(|(n, v)| (n as u64, v)),
            (reclaim::ManagedTable::OrderedSet(t), true) => t.get_u64(key, little).map(|(n, v)| (n as u64, v)),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(out)
    }

    #[inline]
    pub(crate) fn table_scan_for_each_on_slot<E>(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        cursor: u64,
        limit: u64,
        visit: impl FnMut(&cel_table::SmallBytes, &cel_table::SmallBytes) -> Result<(), E>,
    ) -> Result<Result<(u64, usize), String>, E> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Ok(Err("closed, foreign or incorrect shared resource handle".into()));
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        if let Err(e) = entry.check_access(owner, creator, false) {
            return Ok(Err(e));
        }
        let reclaim::ManagedTable::Set(t) = &entry.table else {
            return Ok(Err("closed, foreign or incorrect shared resource handle".into()));
        };
        let max_page = usize::try_from(limit).unwrap_or(usize::MAX);
        match t.scan_small_for_each(cursor, max_page, usize::MAX, visit)? {
            Ok(pair) => Ok(Ok(pair)),
            Err(e) => Ok(Err(format!("{e:?}"))),
        }
    }

    #[inline]
    pub(crate) fn table_put_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        ordered: bool,
        key: &[u8],
        val: &[u8],
        if_absent: bool,
    ) -> Result<bool, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let cond = if if_absent {
            cel_table::snapshots::Condition::Absent
        } else {
            cel_table::snapshots::Condition::Any
        };
        let res = match (&entry.table, ordered) {
            (reclaim::ManagedTable::Set(t), false) => t.put_bytes(std::borrow::Cow::Borrowed(key), val, cond),
            (reclaim::ManagedTable::OrderedSet(t), true) => t.put_bytes(std::borrow::Cow::Borrowed(key), val, cond),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        res.map_err(table::message)
    }

    #[inline]
    pub(crate) fn table_remove_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        ordered: bool,
        key: &[u8],
    ) -> Result<bool, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let removed = match (&entry.table, ordered) {
            (reclaim::ManagedTable::Set(t), false) => t.remove(key, None),
            (reclaim::ManagedTable::OrderedSet(t), true) => t.remove(key, None),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(removed)
    }

    #[inline]
    pub(crate) fn ets_insert_u64_4_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        c0: u64,
        c1: u64,
        c2: u64,
        c3: u64,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let schema = match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => t.schema(),
            reclaim::ManagedTable::EtsOrderedSet(t) => t.schema(),
            reclaim::ManagedTable::EtsBag(t) => t.schema(),
            reclaim::ManagedTable::EtsDuplicateBag(t) => t.schema(),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        if schema.var_count != 0 || schema.fixed_count != 4 {
            return Err("ets insert_u64_4 requires a 4-column fixed scalar schema".into());
        }
        let row = cel_table::ets::RowPayload::from_inline_fixed([c0, c1, c2, c3]);
        let ok = match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => t.insert(row),
            reclaim::ManagedTable::EtsOrderedSet(t) => t.insert(row),
            reclaim::ManagedTable::EtsBag(t) => t.insert(row),
            reclaim::ManagedTable::EtsDuplicateBag(t) => t.insert(row),
            _ => unreachable!(),
        };
        Ok(u64::from(ok))
    }

    #[inline]
    pub(crate) fn ets_len_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let n = match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => t.len(),
            reclaim::ManagedTable::EtsOrderedSet(t) => t.len(),
            reclaim::ManagedTable::EtsBag(t) => t.len(),
            reclaim::ManagedTable::EtsDuplicateBag(t) => t.len(),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(n as u64)
    }

    #[inline]
    pub(crate) fn ets_lookup_element_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: u64,
        col: u64,
    ) -> Result<Option<u64>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let col = col as usize;
        match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => {
                if let Ok(desc) = t.schema().col_desc(col) {
                    if let cel_table::ets::ColSlot::Fixed { slot, .. } = desc.slot {
                        if matches!(t.schema().key_kind, cel_table::ets::KeyKind::SingleU64 { .. }) {
                            return Ok(t.lookup_element_u64_fixed(key, slot as usize));
                        }
                    }
                }
                match t.lookup_element(cel_table::ets::KeyRef::U64(key), col) {
                    Ok(Some(cel_table::ets::CellValue::Scalar(v))) => Ok(Some(v)),
                    Ok(Some(_)) => Err(format!("ets column {col} is not a scalar")),
                    Ok(None) => Ok(None),
                    Err(e) => Err(format!("{e:?}")),
                }
            }
            reclaim::ManagedTable::EtsOrderedSet(t) => {
                match t.lookup_element(cel_table::ets::KeyRef::U64(key), col) {
                    Ok(Some(cel_table::ets::CellValue::Scalar(v))) => Ok(Some(v)),
                    Ok(Some(_)) => Err(format!("ets column {col} is not a scalar")),
                    Ok(None) => Ok(None),
                    Err(e) => Err(format!("{e:?}")),
                }
            }
            _ => Err("closed, foreign or incorrect shared resource handle".into()),
        }
    }

    #[inline]
    pub(crate) fn ets_update_counter_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: u64,
        col: u64,
        delta: i64,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let op = cel_table::ets::CounterOp::add(col as usize, delta);
        let next = match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => {
                t.update_counter(cel_table::ets::KeyRef::U64(key), op).map_err(|e| format!("{e:?}"))?
            }
            reclaim::ManagedTable::EtsOrderedSet(t) => {
                t.update_counter(cel_table::ets::KeyRef::U64(key), op).map_err(|e| format!("{e:?}"))?
            }
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(next as u64)
    }

    #[inline]
    pub(crate) fn ets_update_element_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: u64,
        col: u64,
        val: u64,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let ok = match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => t
                .update_element(
                    cel_table::ets::KeyRef::U64(key),
                    col as usize,
                    cel_table::ets::CellValue::Scalar(val),
                )
                .map_err(|e| format!("{e:?}"))?,
            reclaim::ManagedTable::EtsOrderedSet(t) => t
                .update_element(
                    cel_table::ets::KeyRef::U64(key),
                    col as usize,
                    cel_table::ets::CellValue::Scalar(val),
                )
                .map_err(|e| format!("{e:?}"))?,
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(u64::from(ok))
    }

    #[inline]
    pub(crate) fn ets_member_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: u64,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let ok = match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => {
                t.member(cel_table::ets::KeyRef::U64(key)).map_err(|e| format!("{e:?}"))?
            }
            reclaim::ManagedTable::EtsOrderedSet(t) => t.member(cel_table::ets::KeyRef::U64(key)),
            reclaim::ManagedTable::EtsBag(t) => {
                t.member(cel_table::ets::KeyRef::U64(key)).map_err(|e| format!("{e:?}"))?
            }
            reclaim::ManagedTable::EtsDuplicateBag(t) => {
                t.member(cel_table::ets::KeyRef::U64(key)).map_err(|e| format!("{e:?}"))?
            }
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(u64::from(ok))
    }

    #[inline]
    pub(crate) fn ets_delete_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: u64,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let ok = match &entry.table {
            reclaim::ManagedTable::EtsSet(t) => {
                t.delete(cel_table::ets::KeyRef::U64(key)).map_err(|e| format!("{e:?}"))?
            }
            reclaim::ManagedTable::EtsOrderedSet(t) => t.delete(cel_table::ets::KeyRef::U64(key)),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(u64::from(ok))
    }

    pub(crate) fn table_len_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        ordered: bool,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let n = match (&entry.table, ordered) {
            (reclaim::ManagedTable::Set(t), false) => t.len(),
            (reclaim::ManagedTable::OrderedSet(t), true) => t.len(),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(n as u64)
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn table_scan_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        cursor: u64,
        limit: u64,
    ) -> Result<(u64, Vec<(cel_table::SmallBytes, cel_table::SmallBytes)>), String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::Set(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        t.scan_small(cursor, usize::try_from(limit).unwrap_or(usize::MAX), usize::MAX).map_err(table::message)
    }

    #[inline]
    pub(crate) fn ordered_first_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.first_small())
    }

    #[inline]
    pub(crate) fn ordered_next_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.next_small(key))
    }

    pub(crate) fn ordered_first_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        little: bool,
    ) -> Result<Option<(cel_table::SmallBytes, u64, u64)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.first_small_u64(little).map(|(k, n, v)| (k, n as u64, v)))
    }

    pub(crate) fn ordered_next_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
        little: bool,
    ) -> Result<Option<(cel_table::SmallBytes, u64, u64)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.next_small_u64(key, little).map(|(k, n, v)| (k, n as u64, v)))
    }

    #[inline]
    pub(crate) fn ordered_last_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.last_small())
    }

    #[inline]
    pub(crate) fn ordered_prev_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.prev_small(key))
    }

    pub(crate) fn ordered_last_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        little: bool,
    ) -> Result<Option<(cel_table::SmallBytes, u64, u64)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.last_small_u64(little).map(|(k, n, v)| (k, n as u64, v)))
    }

    pub(crate) fn ordered_prev_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
        little: bool,
    ) -> Result<Option<(cel_table::SmallBytes, u64, u64)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.prev_small_u64(key, little).map(|(k, n, v)| (k, n as u64, v)))
    }

    #[inline]
    pub(crate) fn ordered_range_for_each_on_slot<E>(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        start: &[u8],
        end: &[u8],
        limit: u64,
        f: impl FnMut(&cel_table::SmallBytes, &cel_table::SmallBytes) -> Result<(), E>,
    ) -> Result<usize, Result<String, E>> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err(Ok("closed, foreign or incorrect shared resource handle".into()));
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err(Ok("closed, foreign or incorrect shared resource handle".into()));
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false).map_err(Ok)?;
        let cap = usize::try_from(limit).unwrap_or(usize::MAX);
        t.range_for_each(start, end, cap, usize::MAX, f)
            .map_err(|e| match e {
                Ok(err) => Ok(table::message(err)),
                Err(cb) => Err(cb),
            })
    }

    #[inline]
    pub(crate) fn ordered_prefix_for_each_on_slot<E>(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        prefix: &[u8],
        limit: u64,
        f: impl FnMut(&cel_table::SmallBytes, &cel_table::SmallBytes) -> Result<(), E>,
    ) -> Result<usize, Result<String, E>> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err(Ok("closed, foreign or incorrect shared resource handle".into()));
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err(Ok("closed, foreign or incorrect shared resource handle".into()));
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false).map_err(Ok)?;
        let cap = usize::try_from(limit).unwrap_or(usize::MAX);
        t.prefix_for_each(prefix, cap, usize::MAX, f)
            .map_err(|e| match e {
                Ok(err) => Ok(table::message(err)),
                Err(cb) => Err(cb),
            })
    }

    pub(crate) fn table_get_raw(&self, owner: u64, ordered: bool, id: u64, key: &[u8]) -> Result<Option<cel_table::SmallBytes>, String> {
        let module = if ordered { "ordered_set_table" } else { "table" };
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        if slot_entry.value().module() != module {
            return Err("closed, foreign or incorrect shared resource handle".into());
        }
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let out = match &entry.table {
            reclaim::ManagedTable::Set(t) => t.get(key).map(|s| s.bytes),
            reclaim::ManagedTable::OrderedSet(t) => t.get(key).map(|s| s.bytes),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(out)
    }

    pub(crate) fn table_scan_raw(
        &self,
        owner: u64,
        id: u64,
        cursor: u64,
        limit: u64,
    ) -> Result<(u64, Vec<(cel_table::SmallBytes, cel_table::SmallBytes)>), String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::Set(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        t.scan_small(cursor, usize::try_from(limit).unwrap_or(usize::MAX), usize::MAX).map_err(table::message)
    }

    pub(crate) fn ordered_table_first_raw(
        &self,
        owner: u64,
        id: u64,
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.first_small())
    }

    pub(crate) fn ordered_table_next_raw(
        &self,
        owner: u64,
        id: u64,
        key: &[u8],
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.next_small(key))
    }

    pub(crate) fn ordered_table_last_raw(
        &self,
        owner: u64,
        id: u64,
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.last_small())
    }

    pub(crate) fn ordered_table_prev_raw(
        &self,
        owner: u64,
        id: u64,
        key: &[u8],
    ) -> Result<Option<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        Ok(t.prev_small(key))
    }

    pub(crate) fn ordered_table_range_raw(
        &self,
        owner: u64,
        id: u64,
        start: &[u8],
        end: &[u8],
        limit: u64,
    ) -> Result<Vec<(cel_table::SmallBytes, cel_table::SmallBytes)>, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let reclaim::ManagedTable::OrderedSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        t.range_small(start, end, usize::try_from(limit).unwrap_or(usize::MAX), usize::MAX).map_err(table::message)
    }

    pub(crate) fn table_put_raw(&self, owner: u64, ordered: bool, id: u64, key: &[u8], val: &[u8], if_absent: bool) -> Result<bool, String> {
        let module = if ordered { "ordered_set_table" } else { "table" };
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        if slot_entry.value().module() != module {
            return Err("closed, foreign or incorrect shared resource handle".into());
        }
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let cond = if if_absent {
            cel_table::snapshots::Condition::Absent
        } else {
            cel_table::snapshots::Condition::Any
        };
        let res = match &entry.table {
            reclaim::ManagedTable::Set(t) => t.put_bytes(std::borrow::Cow::Borrowed(key), val, cond),
            reclaim::ManagedTable::OrderedSet(t) => t.put_bytes(std::borrow::Cow::Borrowed(key), val, cond),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        res.map_err(table::message)
    }

    pub(crate) fn table_remove_raw(&self, owner: u64, ordered: bool, id: u64, key: &[u8]) -> Result<bool, String> {
        let module = if ordered { "ordered_set_table" } else { "table" };
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        if slot_entry.value().module() != module {
            return Err("closed, foreign or incorrect shared resource handle".into());
        }
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let out = match &entry.table {
            reclaim::ManagedTable::Set(t) => t.remove(key, None),
            reclaim::ManagedTable::OrderedSet(t) => t.remove(key, None),
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(out)
    }

    pub(crate) fn table_len_raw(&self, owner: u64, ordered: bool, id: u64) -> Result<u64, String> {
        let module = if ordered { "ordered_set_table" } else { "table" };
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        if slot_entry.value().module() != module {
            return Err("closed, foreign or incorrect shared resource handle".into());
        }
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let out = match &entry.table {
            reclaim::ManagedTable::Set(t) => t.len() as u64,
            reclaim::ManagedTable::OrderedSet(t) => t.len() as u64,
            _ => return Err("closed, foreign or incorrect shared resource handle".into()),
        };
        Ok(out)
    }

    #[inline]
    pub(crate) fn clone_atomic_u64_slot(&self, id: u64) -> Option<(TableSlot, *const u8, *const u64)> {
        let slot = self.slots.clone_arc(id)?;
        let Resource::Atomic(cell) = slot.value() else {
            return None;
        };
        let val_ptr = cell.unsigned_cell_ptr()?;
        let closed_ptr = slot.closed_ptr();
        Some((slot, closed_ptr, val_ptr))
    }

    #[inline]
    pub(crate) fn clone_atomic_u64_array_slot(
        &self,
        id: u64,
    ) -> Option<(TableSlot, *const u8, *const u64, usize)> {
        let slot = self.slots.clone_arc(id)?;
        let Resource::Atomic(cell) = slot.value() else {
            return None;
        };
        let (ptr, len) = cell.unsigned_array_ptr_len()?;
        let closed_ptr = slot.closed_ptr();
        Some((slot, closed_ptr, ptr, len))
    }

    #[inline(always)]
    fn pterm_shard_idx(hash: u64) -> usize {
        ((hash >> PTERM_SHARD_SHIFT) as usize) & (PTERM_SHARDS - 1)
    }

    #[inline]
    pub(crate) fn pterm_get(&self, key: &[u8]) -> Option<cel_table::SmallBytes> {
        let hash = self.constants_hasher.hash_bytes(key);
        let shard = self.constants[Self::pterm_shard_idx(hash)].load();
        shard
            .values
            .find(hash, |(k, _)| k.eq_slice(key))
            .map(|(_, v)| v.clone())
    }

    #[inline]
    pub(crate) fn pterm_get_len(&self, key: &[u8]) -> Option<u64> {
        let hash = self.constants_hasher.hash_bytes(key);
        let shard = self.constants[Self::pterm_shard_idx(hash)].load();
        shard
            .values
            .find(hash, |(k, _)| k.eq_slice(key))
            .map(|(_, v)| v.len() as u64)
    }

    #[inline]
    pub(crate) fn pterm_get_u64(&self, key: &[u8], little: bool) -> Option<(u64, u64)> {
        let hash = self.constants_hasher.hash_bytes(key);
        let shard = self.constants[Self::pterm_shard_idx(hash)].load();
        shard.values.find(hash, |(k, _)| k.eq_slice(key)).map(|(_, v)| {
            let s = v.as_slice();
            let val = if let Ok(arr) = <[u8; 8]>::try_from(s) {
                if little { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
            } else {
                0
            };
            (s.len() as u64, val)
        })
    }

    #[inline]
    pub(crate) fn pterm_put(&self, key: &[u8], value: &[u8]) -> Result<bool, String> {
        use cel_table::hashbrown::hash_table::Entry;
        let hasher = self.constants_hasher;
        let hash = hasher.hash_bytes(key);
        let sidx = Self::pterm_shard_idx(hash);
        let _guard = self.constants_write.lock().unwrap_or_else(|e| e.into_inner());
        let cur_shard = self.constants[sidx].load();
        let cur_bytes = self.pterm_bytes.load(Ordering::Relaxed);
        let cur_len = self.pterm_len.load(Ordering::Relaxed);
        let max_bytes = celc_mir::sum_layout::max_heap_bytes();
        // Short-circuit identical value update without cloning the shard at all!
        if let Some((_, existing_v)) = cur_shard.values.find(hash, |(k, _)| k.eq_slice(key)) {
            if existing_v.eq_slice(value) {
                return Ok(true);
            }
        }
        let mut next_shard = (**cur_shard).clone();
        let (next_len, next_bytes) = match next_shard.values.entry(
            hash,
            |(k, _)| k.eq_slice(key),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            Entry::Occupied(mut occ) => {
                let old_val_len = occ.get().1.len();
                let nb = cur_bytes
                    .saturating_sub(old_val_len)
                    .saturating_add(value.len());
                if nb > max_bytes {
                    return Err("persistent term budget exceeded".into());
                }
                let slot = &mut occ.get_mut().1;
                if !slot.try_overwrite_in_place(value) {
                    *slot = cel_table::SmallBytes::from_slice(value);
                }
                (cur_len, nb)
            }
            Entry::Vacant(vac) => {
                let nb = cur_bytes
                    .saturating_add(key.len())
                    .saturating_add(value.len());
                if nb > max_bytes || cur_len >= MAX_RESOURCES {
                    return Err("persistent term budget exceeded".into());
                }
                vac.insert((
                    cel_table::SmallBytes::from_slice(key),
                    cel_table::SmallBytes::from_slice(value),
                ));
                (cur_len + 1, nb)
            }
        };
        self.constants[sidx].store(Arc::new(next_shard));
        self.pterm_len.store(next_len, Ordering::Release);
        self.pterm_bytes.store(next_bytes, Ordering::Release);
        Ok(true)
    }

    #[inline]
    pub(crate) fn pterm_erase(&self, key: &[u8]) -> bool {
        let hash = self.constants_hasher.hash_bytes(key);
        let sidx = Self::pterm_shard_idx(hash);
        // Lock-free negative check before acquiring write lock!
        if self.constants[sidx]
            .load()
            .values
            .find(hash, |(k, _)| k.eq_slice(key))
            .is_none()
        {
            return false;
        }
        let _guard = self.constants_write.lock().unwrap_or_else(|e| e.into_inner());
        let cur = self.constants[sidx].load();
        if cur.values.find(hash, |(k, _)| k.eq_slice(key)).is_none() {
            return false;
        }
        let mut next_shard = (**cur).clone();
        if let Ok(occ) = next_shard.values.find_entry(hash, |(k, _)| k.eq_slice(key)) {
            let ((_, old_v), _) = occ.remove();
            let removed_bytes = key.len() + old_v.len();
            let cur_bytes = self.pterm_bytes.load(Ordering::Relaxed);
            let cur_len = self.pterm_len.load(Ordering::Relaxed);
            self.constants[sidx].store(Arc::new(next_shard));
            self.pterm_len.store(cur_len.saturating_sub(1), Ordering::Release);
            self.pterm_bytes
                .store(cur_bytes.saturating_sub(removed_bytes), Ordering::Release);
            true
        } else {
            false
        }
    }

    pub(crate) fn pterm_entries(&self) -> Vec<(cel_table::SmallBytes, cel_table::SmallBytes)> {
        let approx = self.pterm_len.load(Ordering::Acquire);
        let mut out = Vec::with_capacity(approx);
        for shard_swap in self.constants.iter() {
            let shard = shard_swap.load();
            if !shard.values.is_empty() {
                out.extend(shard.values.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
        out
    }

    #[inline]
    pub(crate) fn pterm_info(&self) -> (u64, u64) {
        (
            self.pterm_len.load(Ordering::Acquire) as u64,
            self.pterm_bytes.load(Ordering::Acquire) as u64,
        )
    }

    #[inline]
    pub(crate) fn cache_get_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
    ) -> Result<Option<cel_table::SmallBytes>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        Ok(t.get_small(key))
    }
    #[inline]
    pub(crate) fn cache_get_u64_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
        little: bool,
    ) -> Result<Option<(u64, u64)>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        Ok(t.get_u64(key, little).map(|(len, val)| (len as u64, val)))
    }
    #[inline]
    pub(crate) fn cache_put_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
        val: &[u8],
    ) -> Result<bool, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        t.put(key, val).map_err(table::message)
    }
    #[inline]
    pub(crate) fn cache_remove_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
    ) -> Result<bool, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        Ok(t.remove(key))
    }
    #[inline]
    pub(crate) fn cache_put_ex_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
        val: &[u8],
        ttl_ms: u64,
    ) -> Result<bool, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        t.put_ex(key, val, ttl_ms).map_err(table::message)
    }
    #[inline]
    pub(crate) fn cache_ttl_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
    ) -> Result<Option<u64>, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        Ok(t.ttl(key))
    }
    #[inline]
    pub(crate) fn cache_touch_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        key: &[u8],
    ) -> Result<bool, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, true)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        Ok(t.touch(key))
    }
    #[inline]
    pub(crate) fn cache_len_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
    ) -> Result<u64, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, false)?;
        let reclaim::ManagedTable::Cache(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        Ok(t.len() as u64)
    }
    #[inline]
    fn bag_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
        write: bool,
    ) -> Result<&cel_table::bag::BagTable, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, write)?;
        match (&entry.table, duplicate) {
            (reclaim::ManagedTable::Bag(t), false) => Ok(t),
            (reclaim::ManagedTable::DuplicateBag(t), true) => Ok(t),
            _ => Err("closed, foreign or incorrect shared resource handle".into()),
        }
    }
    #[inline]
    pub(crate) fn bag_insert_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
        key: &[u8],
        val: &[u8],
    ) -> Result<bool, String> {
        let t = Self::bag_on_slot(slot_entry, owner, duplicate, true)?;
        t.insert_bytes(std::borrow::Cow::Borrowed(key), val).map_err(table::message)
    }
    #[inline]
    pub(crate) fn bag_contains_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
        key: &[u8],
        val: &[u8],
    ) -> Result<bool, String> {
        let t = Self::bag_on_slot(slot_entry, owner, duplicate, false)?;
        Ok(t.contains(key, val))
    }
    #[inline]
    pub(crate) fn bag_count_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
        key: &[u8],
    ) -> Result<u64, String> {
        let t = Self::bag_on_slot(slot_entry, owner, duplicate, false)?;
        Ok(t.count(key) as u64)
    }
    #[inline]
    pub(crate) fn bag_delete_key_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
        key: &[u8],
    ) -> Result<u64, String> {
        let t = Self::bag_on_slot(slot_entry, owner, duplicate, true)?;
        Ok(t.delete_key(key) as u64)
    }
    #[inline]
    pub(crate) fn bag_delete_object_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
        key: &[u8],
        val: &[u8],
    ) -> Result<u64, String> {
        let t = Self::bag_on_slot(slot_entry, owner, duplicate, true)?;
        Ok(t.delete_object(key, val) as u64)
    }
    #[inline]
    pub(crate) fn bag_len_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
    ) -> Result<u64, String> {
        let t = Self::bag_on_slot(slot_entry, owner, duplicate, false)?;
        Ok(t.len() as u64)
    }
    #[inline]
    pub(crate) fn bag_lookup_for_each_on_slot<E>(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        duplicate: bool,
        key: &[u8],
        f: impl FnMut(&cel_table::SmallBytes) -> Result<(), E>,
    ) -> Result<usize, Result<String, E>> {
        let t = Self::bag_on_slot(slot_entry, owner, duplicate, false).map_err(Ok)?;
        t.lookup_for_each(key, usize::MAX, f).map_err(|e| match e {
            Ok(err) => Ok(table::message(err)),
            Err(cb) => Err(cb),
        })
    }
    #[inline]
    fn zset_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        write: bool,
    ) -> Result<&cel_table::zset::ZSetTable, String> {
        let Resource::Table(entry) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let creator = slot_entry.owner.load(Ordering::Acquire);
        entry.check_access(owner, creator, write)?;
        let reclaim::ManagedTable::ZSet(t) = &entry.table else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        Ok(t)
    }
    #[inline]
    pub(crate) fn zset_zadd_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        member: &[u8],
        score: f64,
    ) -> Result<bool, String> {
        Self::zset_on_slot(slot_entry, owner, true)?.zadd(member, score)
    }
    #[inline]
    pub(crate) fn zset_zincrby_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        member: &[u8],
        delta: f64,
    ) -> Result<f64, String> {
        Self::zset_on_slot(slot_entry, owner, true)?.zincrby(member, delta)
    }
    #[inline]
    pub(crate) fn zset_zscore_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        member: &[u8],
    ) -> Result<Option<f64>, String> {
        Ok(Self::zset_on_slot(slot_entry, owner, false)?.zscore(member))
    }
    #[inline]
    pub(crate) fn zset_zrem_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        member: &[u8],
    ) -> Result<bool, String> {
        Ok(Self::zset_on_slot(slot_entry, owner, true)?.zrem(member))
    }
    #[inline]
    pub(crate) fn zset_zrank_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        member: &[u8],
        reverse: bool,
    ) -> Result<Option<u64>, String> {
        let t = Self::zset_on_slot(slot_entry, owner, false)?;
        let rank = if reverse { t.zrevrank(member) } else { t.zrank(member) };
        Ok(rank.map(|r| r as u64))
    }
    #[inline]
    pub(crate) fn zset_zrange_for_each_on_slot<E>(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        start: u64,
        stop: u64,
        reverse: bool,
        f: impl FnMut(&cel_table::SmallBytes, f64) -> Result<(), E>,
    ) -> Result<usize, Result<String, E>> {
        let t = Self::zset_on_slot(slot_entry, owner, false).map_err(Ok)?;
        t.zrange_for_each(start as usize, stop as usize, usize::MAX, reverse, f)
            .map_err(Err)
    }
    #[inline]
    pub(crate) fn zset_zrange_by_score_for_each_on_slot<E>(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
        min_score: f64,
        max_score: f64,
        limit: u64,
        f: impl FnMut(&cel_table::SmallBytes, f64) -> Result<(), E>,
    ) -> Result<usize, Result<String, E>> {
        let t = Self::zset_on_slot(slot_entry, owner, false).map_err(Ok)?;
        let cap = usize::try_from(limit).unwrap_or(usize::MAX);
        t.zrange_by_score_for_each(min_score, max_score, cap, f)
    }
    #[inline]
    pub(crate) fn zset_len_on_slot(
        slot_entry: &slot_dir::SlotEntry<Resource>,
        owner: u64,
    ) -> Result<u64, String> {
        Ok(Self::zset_on_slot(slot_entry, owner, false)?.len() as u64)
    }
    #[inline]
    pub(crate) fn table_whereis_raw(&self, module: &str, name: &str) -> Option<u64> {
        self.lookup_name(module, name)
    }
    #[inline]
    pub(crate) fn mutex_arc(&self, id: u64) -> Option<Arc<ActorMutex>> {
        let slot_entry = self.slots.read(id)?;
        let Resource::Mutex(lock) = slot_entry.value() else {
            return None;
        };
        Some(Arc::clone(lock))
    }
    #[inline]
    pub(crate) fn mutex_try_lock(&self, owner: u64, scope: &Weak<AtomicBool>, id: u64) -> Result<bool, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Mutex(lock) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        lock.try_lock(scope, owner)
    }
    #[inline]
    pub(crate) fn mutex_unlock(&self, scope: &Weak<AtomicBool>, id: u64) -> Result<bool, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Mutex(lock) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        lock.unlock(scope)
    }
    pub(crate) fn atomic_u64(&self, op: AtomicU64Op, id: u64, arg: u64) -> Result<u64, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Atomic(cell) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        cell.execute_u64(op, arg)
    }

    pub(crate) fn atomic_array_u64(
        &self,
        op: AtomicU64Op,
        id: u64,
        index: u64,
        arg: u64,
    ) -> Result<u64, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Atomic(cell) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        cell.execute_array_u64(op, index, arg)
    }

    pub(crate) fn atomic_array_len(&self, id: u64) -> Result<u64, String> {
        let Some(slot_entry) = self.slots.read(id) else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        let Resource::Atomic(cell) = slot_entry.value() else {
            return Err("closed, foreign or incorrect shared resource handle".into());
        };
        match cell {
            atomic::Atomic::UnsignedArray(a) => Ok(a.len() as u64),
            atomic::Atomic::SignedArray(a) => Ok(a.len() as u64),
            _ => Err("atomic operation does not match the cell type or arguments".into()),
        }
    }
    pub(crate) fn execute(
        &self,
        owner: u64,
        scope: &Weak<AtomicBool>,
        module: &str,
        op: &str,
        args: &mut [Value],
        owns_resources: &mut bool,
    ) -> Result<Action, String> {
        self.execute_with_shape(owner, scope, module, op, args, owns_resources, None)
    }

    pub(crate) fn execute_with_shape(
        &self,
        owner: u64,
        scope: &Weak<AtomicBool>,
        module: &str,
        op: &str,
        args: &mut [Value],
        owns_resources: &mut bool,
        expected: Option<&ValueShape>,
    ) -> Result<Action, String> {
        if module == "logger" {
            let reply = match (op, &*args) {
                ("add", [Value::Text(id), Value::U64(minimum), Value::U64(kind), Value::U64(handle)]) => {
                    if id.is_empty() || id.len() > 255 || *kind > 2 {
                        return Err("invalid log handler".into());
                    }
                    let mut handlers = self.log_handlers.write().unwrap_or_else(|e| e.into_inner());
                    if handlers.contains_key(id) { return Err("log handler already registered".into()); }
                    handlers.insert(id.clone(), LogHandler { minimum: *minimum, kind: *kind, handle: *handle });
                    Value::Bool(true)
                }
                ("remove", [Value::Text(id)]) => {
                    let mut handlers = self.log_handlers.write().unwrap_or_else(|e| e.into_inner());
                    Value::Bool(handlers.remove(id).is_some())
                }
                ("targets", [Value::U64(level)]) => {
                    let handlers = self.log_handlers.read().unwrap_or_else(|e| e.into_inner());
                    let targets: Vec<_> = handlers.values().filter(|h| *level >= h.minimum)
                        .map(|h| Value::Record(vec![Value::U64(h.kind), Value::U64(h.handle)])).collect();
                    Value::Vector { capacity: targets.len(), elements: targets.into() }
                }
                _ => return Err("invalid log handler operation".into()),
            };
            return Ok(Action::Reply(reply));
        }
        if module == "persistent_term" {
            let sb_to_shared = |sb: &cel_table::SmallBytes| -> celc_mir::sum_layout::SharedBytes {
                if let Some(arc) = sb.as_heap_arc() {
                    celc_mir::sum_layout::SharedBytes::from(Arc::clone(arc))
                } else if let Ok(word) = <[u8; 8]>::try_from(sb.as_slice()) {
                    celc_mir::sum_layout::SharedBytes::from(word)
                } else {
                    celc_mir::sum_layout::SharedBytes::from(sb.as_slice())
                }
            };
            match (op, &*args) {
                ("entries", []) => {
                    let entries = self.pterm_entries();
                    let items: Vec<Value> = entries
                        .iter()
                        .map(|(k, v)| {
                            Value::Record(vec![
                                Value::Bytes(sb_to_shared(k)),
                                Value::Bytes(sb_to_shared(v)),
                            ])
                        })
                        .collect();
                    return Ok(Action::Reply(Value::Vector {
                        capacity: items.len(),
                        elements: items.into(),
                    }));
                }
                ("info", []) => {
                    let (count, bytes) = self.pterm_info();
                    return Ok(Action::Reply(Value::Record(vec![
                        Value::U64(count),
                        Value::U64(bytes),
                    ])));
                }
                ("get", [Value::Bytes(key)]) => {
                    let found = self.pterm_get(key.as_slice());
                    return Ok(Action::Reply(found.map_or(Value::None, |v| {
                        Value::Some(Box::new(Value::Bytes(sb_to_shared(&v))))
                    })));
                }
                ("erase", [Value::Bytes(key)]) => {
                    return Ok(Action::Reply(Value::Bool(self.pterm_erase(key.as_slice()))));
                }
                ("put", [Value::Bytes(key), Value::Bytes(value)]) => {
                    let ok = self.pterm_put(key.as_slice(), value.as_slice())?;
                    return Ok(Action::Reply(Value::Bool(ok)));
                }
                _ => {
                    if args.first().is_none_or(|v| !matches!(v, Value::Bytes(_)))
                        && matches!(op, "get" | "put" | "erase")
                    {
                        return Err("expected binary constant key".into());
                    }
                    return Err("invalid persistent term operation".into());
                }
            }
        }
        if op == "new" || op.starts_with("new_") {
            let resource = match module {
                m if is_table_module(m) => Resource::Table(Box::new(TableEntry::new(table::create(m, op, args)?))),
                "atomic" => Resource::Atomic(atomic::create(op, args)?),
                "mutex" if args.is_empty() => Resource::Mutex(Arc::default()),
                _ => return Err("invalid shared resource constructor".into()),
            };
            let handle = self.insert(owner, resource)?;
            *owns_resources = true;
            return Ok(Action::Reply(handle));
        }
        if op == "memory_stats" && is_table_module(module) {
            if !args.is_empty() {
                return Err("memory_stats expects no arguments".into());
            }
            let m = self.memory_attribution();
            return Ok(Action::Reply(Value::Record(vec![
                Value::U64(m.table_count as u64),
                Value::U64(m.live_entries as u64),
                Value::U64(m.live_bytes as u64),
                Value::U64(m.reserved_bytes as u64),
            ])));
        }
        if op == "self_id" && is_table_module(module) {
            if !args.is_empty() {
                return Err("self_id expects no arguments".into());
            }
            if !*owns_resources {
                self.owner_shard(owner)
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .known_live_actors
                    .insert(owner);
                *owns_resources = true;
            }
            return Ok(Action::Reply(Value::U64(owner)));
        }
        if op == "whereis" && is_table_module(module) {
            let [Value::Text(name)] = args else {
                return Err("whereis expects a table name string".into());
            };
            let found = self.lookup_name(module, name.as_str());
            return Ok(Action::Reply(
                found.map_or(Value::None, |id| Value::Some(Box::new(Value::U64(id)))),
            ));
        }
        let Some((Value::U64(id), args)) = args.split_first_mut() else {
            return Err("expected a shared resource handle".into());
        };
        if op == "close" && args.is_empty() {
            return self.remove(owner, module, *id).map(Action::Reply);
        }
        if op == "set_heir" && is_table_module(module) {
            let [Value::U64(heir)] = args else {
                return Err("set_heir expects a table handle and heir actor id".into());
            };
            let mut eshard = self.entry_shard(*id).write().unwrap_or_else(|e| e.into_inner());
            let Some(&(creator, _)) = eshard.entries.get(id) else {
                return Err("closed, foreign or incorrect shared resource handle".into());
            };
            {
                let entry = self.slots.read(*id).expect("indexed slot");
                if entry.value().module() != module || creator != owner {
                    return Err("only the owner can configure a table heir".into());
                }
            }
            if *heir == 0 {
                let old_heir = eshard.heirs.remove(id);
                drop(eshard);
                if let Some(old) = old_heir {
                    self.quotas.active_heirs.fetch_sub(1, Ordering::Relaxed);
                    self.remove_by_heir(old, *id);
                }
                return Ok(Action::Reply(Value::Bool(true)));
            }
            if *heir == owner {
                return Err("a table owner cannot set itself as heir".into());
            }
            // Lock order: Level 1 (entry_shard) -> Level 2 (owner_shard[heir]).
            {
                let mut hshard = self.owner_shard(*heir).write().unwrap_or_else(|e| e.into_inner());
                if !hshard.known_live_actors.contains(heir) {
                    return Err("heir actor is not alive or not registered in this domain".into());
                }
                hshard.by_heir.entry(*heir).or_default().insert(*id);
            }
            let prev_heir = eshard.heirs.insert(*id, *heir);
            drop(eshard);
            if let Some(old) = prev_heir {
                if old != *heir {
                    self.remove_by_heir(old, *id);
                }
            } else {
                self.quotas.active_heirs.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(Action::Reply(Value::Bool(true)));
        }
        if op == "give_away" && is_table_module(module) {
            let [Value::U64(new_owner)] = args else {
                return Err("give_away expects a table handle and target actor id".into());
            };
            let mut eshard = self.entry_shard(*id).write().unwrap_or_else(|e| e.into_inner());
            let Some(&(creator, _)) = eshard.entries.get(id) else {
                return Err("closed, foreign or incorrect shared resource handle".into());
            };
            {
                let entry = self.slots.read(*id).expect("indexed slot");
                if entry.value().module() != module || creator != owner {
                    return Err("only the owner can give away a table".into());
                }
            }
            if *new_owner == owner {
                return Ok(Action::Reply(Value::Bool(true)));
            }
            let old_idx = (owner as usize) & self.shard_mask;
            let new_idx = (*new_owner as usize) & self.shard_mask;
            let mut cleared_heir = false;
            if old_idx == new_idx {
                let mut oshard = self.owner_shards[old_idx].write().unwrap_or_else(|e| e.into_inner());
                if !oshard.known_live_actors.contains(new_owner) {
                    return Err("target actor is not alive or not registered in this domain".into());
                }
                if let Some(old_set) = oshard.by_owner.get_mut(&owner) {
                    old_set.remove(id);
                    if old_set.is_empty() {
                        oshard.by_owner.remove(&owner);
                    }
                }
                if eshard.heirs.get(id) == Some(new_owner) {
                    eshard.heirs.remove(id);
                    cleared_heir = true;
                    if let Some(set) = oshard.by_heir.get_mut(new_owner) {
                        set.remove(id);
                        if set.is_empty() {
                            oshard.by_heir.remove(new_owner);
                        }
                    }
                }
                eshard.entries.get_mut(id).unwrap().0 = *new_owner;
                self.slots.update_owner(*id, *new_owner);
                oshard.by_owner.entry(*new_owner).or_default().insert(*id);
            } else {
                let (lo, hi) = if old_idx < new_idx { (old_idx, new_idx) } else { (new_idx, old_idx) };
                let mut g_lo = self.owner_shards[lo].write().unwrap_or_else(|e| e.into_inner());
                let mut g_hi = self.owner_shards[hi].write().unwrap_or_else(|e| e.into_inner());
                let (old_shard, new_shard) = if old_idx < new_idx { (&mut *g_lo, &mut *g_hi) } else { (&mut *g_hi, &mut *g_lo) };
                if !new_shard.known_live_actors.contains(new_owner) {
                    return Err("target actor is not alive or not registered in this domain".into());
                }
                if let Some(old_set) = old_shard.by_owner.get_mut(&owner) {
                    old_set.remove(id);
                    if old_set.is_empty() {
                        old_shard.by_owner.remove(&owner);
                    }
                }
                if eshard.heirs.get(id) == Some(new_owner) {
                    eshard.heirs.remove(id);
                    cleared_heir = true;
                    if let Some(set) = new_shard.by_heir.get_mut(new_owner) {
                        set.remove(id);
                        if set.is_empty() {
                            new_shard.by_heir.remove(new_owner);
                        }
                    }
                }
                eshard.entries.get_mut(id).unwrap().0 = *new_owner;
                self.slots.update_owner(*id, *new_owner);
                new_shard.by_owner.entry(*new_owner).or_default().insert(*id);
            }
            if cleared_heir {
                self.quotas.active_heirs.fetch_sub(1, Ordering::Relaxed);
            }
            return Ok(Action::Reply(Value::Bool(true)));
        }
        if op == "register_name" && is_table_module(module) {
            let [Value::Text(name)] = args else {
                return Err("register_name expects a table handle and name string".into());
            };
            if name.is_empty() || name.len() > MAX_TABLE_NAME_BYTES {
                return Err("table name must be 1..=128 bytes".into());
            }
            let mut eshard = self.entry_shard(*id).write().unwrap_or_else(|e| e.into_inner());
            let Some(&(creator, _)) = eshard.entries.get(id) else {
                return Err("closed, foreign or incorrect shared resource handle".into());
            };
            {
                let entry = self.slots.read(*id).expect("indexed slot");
                if entry.value().module() != module || creator != owner {
                    return Err("only the owner can register a table name".into());
                }
            }
            // Lock order: Level 1 (entry_shard) -> Level 3 (name_shard).
            {
                let mut nshard = self.name_shard(name.as_str()).write().unwrap_or_else(|e| e.into_inner());
                if nshard.names.contains_key(name.as_str()) {
                    return Ok(Action::Reply(Value::Bool(false)));
                }
                nshard.names.insert(name.clone(), *id);
            }
            let old_name = eshard.by_id_name.insert(*id, name.clone());
            drop(eshard);
            if let Some(old) = old_name {
                self.remove_name_entry(&old, *id);
                // named_tables net change is 0 (added 1, removed 1 in remove_name_entry -> add 1 now).
                self.quotas.named_tables.fetch_add(1, Ordering::Relaxed);
            } else {
                self.quotas.named_tables.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(Action::Reply(Value::Bool(true)));
        }
        let slot_entry = self
            .slots
            .read(*id)
            .filter(|e| e.value().module() == module)
            .ok_or("closed, foreign or incorrect shared resource handle")?;
        let creator = slot_entry.owner.load(Ordering::Acquire);
        let value = match slot_entry.value() {
            Resource::Atomic(cell) => cell.execute(op, args)?,
            Resource::Table(entry) => {
                if op == "owner_id" {
                    if !args.is_empty() {
                        return Err("owner_id expects only the table handle".into());
                    }
                    Value::U64(creator)
                } else if op == "set_access" {
                    let [Value::Text(mode)] = args else {
                        return Err("set_access expects a mode string".into());
                    };
                    if creator != owner {
                        return Err("only the owner can change table access".into());
                    }
                    entry.set_access(mode)?;
                    Value::Bool(true)
                } else {
                    entry.check_access(owner, creator, table::is_write_op(module, op))?;
                    let (reply, detached) = table::execute(&entry.table, op, args, expected)?;
                    drop(slot_entry);
                    if let Some((count, payloads)) = detached {
                        if count > reclaim::INLINE_DETACHED_ENTRIES
                            && self.prepare_reclaimer().is_ok()
                        {
                            self.reclaimer.submit_detached(payloads);
                        } else {
                            drop(payloads);
                        }
                        return Ok(Action::Reply(reply));
                    }
                    reply
                }
            }
            Resource::Mutex(lock) => match (op, args) {
                ("try_lock", []) => Value::Bool(lock.try_lock(scope, owner)?),
                ("unlock", []) => Value::Bool(lock.unlock(scope)?),
                ("holder", []) => lock.holder().map_or(Value::None, |id| Value::Some(Box::new(Value::U64(id)))),
                ("lock_timeout", [Value::U64(ms)]) => {
                    if lock.try_lock(scope, owner)? {
                        Value::Bool(true)
                    } else if *ms == 0 {
                        Value::Bool(false)
                    } else {
                        return Ok(Action::Wait);
                    }
                }
                _ => return Err("invalid mutex operation or timeout".into()),
            },
        };
        Ok(Action::Reply(value))
    }
    pub(crate) fn poll(&self) -> bool {
        self.waiters.poll()
    }
    pub(crate) fn wait_mutex(&self, effect: Effect) -> Result<bool, Fault> {
        // The waiter may outlive this lookup. Keep the mutex itself, not its
        // directory entry or reservation. Logical close still wakes the waiter.
        let lock = match effect.request().arguments.as_slice() {
            [Value::U64(id), Value::U64(_)] => {
                self.slots.read(*id).and_then(|e| match e.value() {
                    Resource::Mutex(lock) => Some(Arc::clone(lock)),
                    _ => None,
                })
            }
            _ => None,
        };
        self.waiters.submit(lock, effect)
    }
}

#[cfg(test)]
#[path="concurrent/observer_tests.rs"] mod observer_tests;
#[cfg(test)]
mod reclaim_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;
    use cel_table::snapshots::{Condition, SnapshotTable};

    fn small_table(pool: &Registry, owner: u64) -> u64 {
        let table = ManagedTable::Set(SnapshotTable::new(1, 2, 8));
        let resource = Resource::Table(Box::new(TableEntry::new(table)));
        let Value::U64(id) = pool.insert(owner, resource).unwrap() else { panic!("table handle") };
        id
    }

    fn quotas(pool: &Registry) -> (usize, u128, u128) {
        pool.quotas.snapshot_quotas()
    }
    fn has_entry(pool: &Registry, id: u64) -> bool {
        pool.entry_shard(id).read().unwrap().entries.contains_key(&id)
    }
    fn total_entries(pool: &Registry) -> usize {
        pool.entry_shards.iter().map(|s| s.read().unwrap().entries.len()).sum()
    }
    fn owner_handles(pool: &Registry, owner: u64) -> Option<HashSet<u64>> {
        pool.owner_shard(owner).read().unwrap().by_owner.get(&owner).cloned()
    }
    fn total_owners(pool: &Registry) -> usize {
        pool.owner_shards.iter().map(|s| s.read().unwrap().by_owner.len()).sum()
    }

    #[test]
    fn raw_table_put_reports_the_same_quota_errors_as_managed_put() {
        let pool = Registry::default();
        let owner = 1;
        let id = small_table(&pool, owner);
        let point = celc_async_mir::owned::table_point("std::table::put").unwrap();
        let check = |key: &[u8], value: &[u8], expected: &str| {
            let mut args = [Value::U64(id), Value::bytes(key.to_vec()), Value::bytes(value.to_vec())];
            assert_eq!(pool.table_point(owner, &Weak::new(), point, &mut args, &mut false, None).unwrap_err(), expected);
            assert_eq!(pool.table_put_raw(owner, false, id, key, value, false).unwrap_err(), expected);
        };

        check(b"a", b"012345678", "table byte limit reached");
        assert!(pool.table_put_raw(owner, false, id, b"a", b"1", false).unwrap());
        assert!(pool.table_put_raw(owner, false, id, b"b", b"2", false).unwrap());
        check(b"c", b"3", "table entry limit reached");
    }

    #[test]
    fn unrelated_reader_does_not_hold_closed_resource_quota_at_capacity() {
        let pool = Registry::default();
        let other = Registry::default();
        let foreign = small_table(&other, 1);
        let id = small_table(&pool, 2);
        {
            let mut q = pool.quotas.slots.lock().unwrap_or_else(|e| e.into_inner());
            pool.quotas.reserved.store(MAX_RESOURCES, Ordering::Release);
            q.next_fresh_slot = MAX_RESOURCES;
        }

        let held = other.slots.read(foreign).unwrap();
        // Keep the foreign read active from before close through replacement admission.
        std::thread::scope(|s| {
            s.spawn(|| {
                assert_eq!(pool.remove(2, "table", id).unwrap(), Value::Bool(true));
                assert_eq!(quotas(&pool), (MAX_RESOURCES - 1, 0, 0));
                let replacement = small_table(&pool, 2);
                assert_ne!(replacement, id);
                assert_eq!(quotas(&pool), (MAX_RESOURCES, 2, 8));
            });
        });
        assert_eq!(held.id, foreign);
    }

    #[test]
    fn owner_retirement_returns_each_quota_after_its_own_last_reader() {
        let pool = Registry::default();
        let held = small_table(&pool, 1);
        let unheld = small_table(&pool, 1);
        let outer = pool.slots.read(held).unwrap();
        assert_eq!(outer.id, held);
        let inner = pool.slots.read(held).unwrap();
        assert_eq!(inner.id, held);
        std::thread::scope(|s| { s.spawn(|| pool.retire(1)); });
        assert_eq!(quotas(&pool), (1, 2, 8), "only the table being read still owns quota");
        assert_eq!(pool.remove(1, "table", held).unwrap(), Value::Bool(false));
        assert_eq!(pool.remove(1, "table", unheld).unwrap(), Value::Bool(false));
        drop(outer);
        assert_eq!(quotas(&pool), (1, 2, 8));
        drop(inner);
        // Deliberately no insert, remove, poll or finish to drive reclamation.
        assert_eq!(quotas(&pool), (0, 0, 0));
    }

    #[test]
    fn nested_reads_of_old_generation_do_not_charge_its_replacement() {
        // Exercise both an early guard and a guard acquired after exhausting
        // ArcSwap's fast per-thread slots as the last outstanding reader.
        for last_index in [0, 31] {
            let pool = Registry::default();
            let old = small_table(&pool, 1);
            let mut readers: Vec<_> = (0..32).map(|_| pool.slots.read(old).unwrap()).collect();
            let last = readers.swap_remove(last_index);
            std::thread::scope(|s| {
                s.spawn(|| {
                    assert_eq!(pool.remove(1, "table", old).unwrap(), Value::Bool(true));
                    assert_eq!(quotas(&pool), (1, 2, 8));
                    let new = small_table(&pool, 2);
                    assert_eq!(slot_dir::slot_index(old), slot_dir::slot_index(new));
                    assert_ne!(old, new);
                    assert!(pool.slots.read(old).is_none());
                    assert_eq!(pool.slots.read(new).unwrap().id, new);
                    assert_eq!(quotas(&pool), (2, 4, 16));
                    assert_eq!(pool.remove(2, "table", new).unwrap(), Value::Bool(true));
                    assert_eq!(quotas(&pool), (1, 2, 8));
                });
            });
            drop(readers);
            assert_eq!(last.id, old);
            assert_eq!(quotas(&pool), (1, 2, 8));
            drop(last);
            assert_eq!(quotas(&pool), (0, 0, 0));
        }
    }

    #[test]
    fn close_invalidates_a_pinned_mutex_before_its_slot_is_reused() {
        let pool = Registry::default();
        let Value::U64(old) = pool.insert(1, Resource::Mutex(Arc::default())).unwrap()
            else { panic!("mutex handle") };
        let reader = pool.slots.read(old).unwrap();
        let Resource::Mutex(lock) = reader.value() else { panic!("expected mutex") };
        let live = Arc::new(AtomicBool::new(true));
        assert_eq!(lock.try_lock(&Arc::downgrade(&live), 1), Ok(true));
        let new = std::thread::scope(|s| s.spawn(|| {
            assert_eq!(pool.remove(1, "mutex", old).unwrap(), Value::Bool(true));
            small_table(&pool, 2)
        }).join().unwrap());
        assert_eq!(slot_dir::slot_index(old), slot_dir::slot_index(new));
        assert!(pool.slots.read(old).is_none());
        assert_eq!(lock.holder(), None);
        assert!(lock.try_lock(&Arc::downgrade(&live), 2).is_err());
        assert_eq!(quotas(&pool), (2, 2, 8));
        drop(reader);
        assert_eq!(quotas(&pool), (1, 2, 8));
        assert_eq!(pool.remove(1, "mutex", old).unwrap(), Value::Bool(false));
        assert_eq!(pool.remove(2, "table", new).unwrap(), Value::Bool(true));
        assert_eq!(quotas(&pool), (0, 0, 0));
    }

    #[test]
    fn owner_index_retirement_preserves_foreign_handles_and_exact_reservations() {
        let pool = Registry::default();
        let new_cell = |owner| {
            let Value::U64(id) = pool.insert(owner, Resource::Atomic(
                atomic::create("new_u64", &[Value::U64(1)]).unwrap(),
            )).unwrap() else { panic!("atomic handle") };
            id
        };
        let new_table = |owner| {
            let Value::U64(id) = pool.insert(owner, Resource::Table(Box::new(TableEntry::new(
                ManagedTable::Set(SnapshotTable::new(1, 2, 8)),
            )))).unwrap() else { panic!("table handle") };
            id
        };
        let a = new_cell(1);
        let b = new_table(1);
        let c = new_table(2);
        let foreign: Vec<_> = (10..138).map(new_cell).collect();
        assert!(pool.remove(2, "atomic", a).is_err());
        assert!(pool.remove(1, "table", a).is_err());
        assert_eq!(pool.remove(1, "atomic", a).unwrap(), Value::Bool(true));
        assert_eq!(pool.remove(1, "atomic", a).unwrap(), Value::Bool(false));
        {
            assert_eq!(owner_handles(&pool, 1), Some(HashSet::from([b])));
            assert_eq!(owner_handles(&pool, 2), Some(HashSet::from([c])));
            assert_eq!(quotas(&pool), (130, 4, 16));
        }
        pool.retire(1);
        pool.retire(1);
        pool.retire(999);
        {
            assert_eq!(owner_handles(&pool, 1), None);
            assert!(!has_entry(&pool, b));
            assert!(has_entry(&pool, c));
            assert!(foreign.iter().all(|id| has_entry(&pool, *id)));
            assert_eq!(quotas(&pool), (129, 2, 8));
        }
        for (owner, id) in (10..138).zip(foreign) {
            assert_eq!(pool.remove(owner, "atomic", id).unwrap(), Value::Bool(true));
        }
        pool.retire(2);
        pool.finish();
        assert_eq!(total_entries(&pool), 0);
        assert_eq!(total_owners(&pool), 0);
        assert_eq!(quotas(&pool), (0, 0, 0));
    }

    #[test]
    fn empty_but_allocated_table_holds_quotas_until_background_reclamation_finishes() {
        for keep_reader in [false, true] {
            check_background_reclamation(keep_reader);
        }
    }

    fn check_background_reclamation(keep_reader: bool) {
        let pool = Registry::default();
        let quotas_arc = Arc::clone(&pool.quotas);
        let (dropped, observed) = mpsc::channel();
        let (allow, blocked) = mpsc::channel();
        // Freeze the worker just after destruction. This makes the in-flight
        // reservation observable independent of machine or scheduler speed.
        pool.reclaimer
            .prepare(move |count, limits| {
                dropped.send(()).unwrap();
                let _ = blocked.recv();
                quotas_arc.release(count, limits);
            })
            .unwrap();
        let table = SnapshotTable::new(32, 1_048_576, 64 * 1024 * 1024);
        for i in 0..8192u64 {
            table
                .put(i.to_be_bytes().into(), Box::new([]), Condition::Absent)
                .unwrap();
        }
        for i in 0..8192u64 {
            assert!(table.remove(&i.to_be_bytes(), None));
        }
        let Value::U64(id) = pool
            .insert(23, Resource::Table(Box::new(TableEntry::new(ManagedTable::Set(table)))))
            .unwrap()
        else {
            panic!("table handle")
        };
        let reader = keep_reader.then(|| pool.slots.read(id).unwrap());
        assert_eq!(pool.remove(23, "table", id).unwrap(), Value::Bool(true));
        assert_eq!(pool.remove(23, "table", id).unwrap(), Value::Bool(false));
        if keep_reader {
            assert_eq!(observed.try_recv(), Err(mpsc::TryRecvError::Empty));
            assert_eq!(quotas(&pool), (1, 1_048_576, 64 * 1024 * 1024));
        }
        drop(reader);
        observed.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            assert_eq!(total_entries(&pool), 0);
            let (res, r, b) = quotas(&pool);
            assert_eq!((r, b, res), (1_048_576, 64 * 1024 * 1024, 1));
        }
        let next = pool.insert(23, Resource::Table(Box::new(TableEntry::new(ManagedTable::Set(
            SnapshotTable::new(1, usize::MAX - 1, usize::MAX - 1),
        ))))).unwrap();
        let Value::U64(id) = next else { panic!("table handle"); };
        assert_eq!(pool.memory_attribution().reserved_entries, usize::MAX);
        assert_eq!(pool.remove(23, "table", id).unwrap(), Value::Bool(true));
        std::thread::scope(|threads| {
            let (started, starting) = mpsc::channel();
            let (finished, stopped) = mpsc::channel();
            let pool = &pool;
            threads.spawn(move || {
                started.send(()).unwrap();
                pool.finish();
                finished.send(()).unwrap();
            });
            starting.recv().unwrap();
            let still_draining = stopped.recv_timeout(Duration::from_millis(20)).is_err();
            allow.send(()).unwrap();
            stopped.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(still_draining);
        });
        let (res, r, b) = quotas(&pool);
        assert_eq!((r, b, res), (0, 0, 0));
    }

    #[test]
    fn atomic_u64_slot_reuse_never_corrupts_new_generation_across_100k_cycles() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let pool = Arc::new(Registry::default());
        let scope = Arc::new(AtomicBool::new(true));
        let weak = Arc::downgrade(&scope);
        let current_id = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        // Seed initial handle.
        let mut owns = false;
        let Action::Reply(Value::U64(first_id)) = pool
            .execute(1, &weak, "atomic", "new_u64", &mut [Value::U64(0)], &mut owns)
            .unwrap()
        else {
            panic!("expected atomic handle");
        };
        current_id.store(first_id, Ordering::Release);

        let pool_w = Arc::clone(&pool);
        let id_w = Arc::clone(&current_id);
        let stop_w = Arc::clone(&stop);

        // Hammer thread: continuously writes 0xDEAD / fetch_add(1) to the published
        // handle (and a cached slot pointer mirroring JIT fast-path behavior).
        let hammer = std::thread::spawn(move || {
            let mut cached: Option<(TableSlot, *const u8, *const u64)> = None;
            while !stop_w.load(Ordering::Relaxed) {
                let id = id_w.load(Ordering::Acquire);
                if id == 0 {
                    continue;
                }
                let _ = pool_w.atomic_u64(AtomicU64Op::Store, id, 0xDEAD_BEEF);
                let _ = pool_w.atomic_u64(AtomicU64Op::FetchAdd, id, 1);
                // Also exercise the cached-slot path used by Cranelift JIT.
                let hit = cached
                    .as_ref()
                    .is_some_and(|(s, cptr, _)| s.id == id && unsafe { **cptr } == 0);
                if hit {
                    let (_, _, vptr) = cached.as_ref().unwrap();
                    let cell = unsafe { &*(*vptr as *const AtomicU64) };
                    cell.store(0xCAFE_BABE, Ordering::SeqCst);
                } else {
                    cached = pool_w.clone_atomic_u64_slot(id);
                }
            }
        });

        let mut active_id = first_id;
        for _ in 0..100_000u32 {
            // Close old handle (releases its slot for immediate reuse).
            let closed = pool
                .execute(1, &weak, "atomic", "close", &mut [Value::U64(active_id)], &mut owns)
                .unwrap();
            assert!(matches!(closed, Action::Reply(Value::Bool(true))));
            // Closed handle must strictly reject subsequent operations.
            assert!(pool.atomic_u64(AtomicU64Op::Load, active_id, 0).is_err());
            assert!(pool.atomic_u64(AtomicU64Op::Store, active_id, 7).is_err());
            assert!(pool.atomic_u64(AtomicU64Op::FetchAdd, active_id, 1).is_err());

            // Allocate a brand-new u64 atomic (reuses slot 0 immediately).
            let Action::Reply(Value::U64(new_id)) = pool
                .execute(1, &weak, "atomic", "new_u64", &mut [Value::U64(0)], &mut owns)
                .unwrap()
            else {
                panic!("expected atomic handle");
            };
            assert_ne!(new_id, active_id);
            // Before publishing `new_id` to the hammer thread, no stale write from
            // `active_id` may EVER contaminate the new atomic's value.
            let val = pool.atomic_u64(AtomicU64Op::Load, new_id, 0).unwrap();
            assert_eq!(val, 0, "stale handle corrupted newly allocated atomic");

            active_id = new_id;
            current_id.store(new_id, Ordering::Release);
        }

        stop.store(true, Ordering::Release);
        hammer.join().unwrap();
        let _ = pool.execute(1, &weak, "atomic", "close", &mut [Value::U64(active_id)], &mut owns);
        pool.finish();
    }

    #[test]
    fn observer_tables_returns_none_when_any_shard_is_write_locked() {
        let pool = Registry::default();
        let _t1 = small_table(&pool, 1);
        let _t2 = small_table(&pool, 2);
        let (total, rows) = pool.observer_tables(None, 16).expect("unlocked snapshot should succeed");
        assert_eq!(total, 2);
        assert_eq!(rows.len(), 2);

        // Hold a write lock on a single shard: observer_tables must return None rather than
        // silently omitting rows from that shard.
        let _write_guard = pool.entry_shards[0].write().unwrap();
        assert!(pool.observer_tables(None, 16).is_none());
        drop(_write_guard);

        let (total_after, rows_after) = pool.observer_tables(None, 16).expect("should succeed after unlock");
        assert_eq!(total_after, 2);
        assert_eq!(rows_after.len(), 2);
    }
}
