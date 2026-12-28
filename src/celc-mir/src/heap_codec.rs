//! Checked, data-only owned heap nodes. Each node stores a canonical typed
//! value blob; child Heap nodes remain bytes, keeping host stacks bounded.
use crate::{
    nested::Signature,
    owned_boundary,
    sum_layout::{Value as V, ValueShape as S},
    value_wire,
};
use serde_json::{Value as J, json};
use std::sync::{Arc, Mutex, OnceLock};
const PACK: &str = "__cel_heap_wire_pack_";
const UNPACK: &str = "__cel_heap_wire_unpack_";
const FORMAT: &str = "__cel_heap_wire_format_";
const MATCH: &str = "__cel_heap_wire_match_";
const OWNED_PACK: &str = "__cel_owned_pack_";
const OWNED_UNPACK: &str = "__cel_owned_unpack_";
const JSON_ENCODE: &str = "__cel_codec_json_enc_";
const JSON_DECODE: &str = "__cel_codec_json_dec_";
const TERM_ENCODE: &str = "__cel_codec_term_enc_";
const TERM_DECODE: &str = "__cel_codec_term_dec_";
const UCT_ENCODE: &str = "__cel_codec_uct_enc_";
const UCT_DECODE: &str = "__cel_codec_uct_dec_";
const UCT_DECODE_DEFAULT: &str = "__cel_codec_uct_dec0_";
const UCT_TERM_EQ: &str = "__cel_codec_uct_eq_";
const UCT_IOLIST_SIZE: &str = "__cel_codec_uct_iosz_";
const UCT_IOLIST_BIN: &str = "__cel_codec_uct_iobin_";
#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation { Format, Pack, Unpack, Match, OwnedPack, OwnedUnpack, JsonEncode, JsonDecode, TermEncode, TermDecode, UctEncode, UctDecode, UctDecodeDefault, TermEq, TermIolistSize, TermIolistBytes }
pub const MAX_SCHEMA: usize = celc_parser::value_limits::DEFAULT_MAX_WIRE_DESCRIPTOR_BYTES;
#[inline]
fn max_schema_bytes() -> usize {
    celc_parser::value_limits::max_wire_descriptor_bytes().unwrap_or(MAX_SCHEMA)
}
pub fn is_builtin(name: &str) -> bool {
    name.starts_with(FORMAT) || name.starts_with(PACK) || name.starts_with(UNPACK) || name.starts_with(MATCH)
        || name.starts_with(OWNED_PACK) || name.starts_with(OWNED_UNPACK)
        || name.starts_with(JSON_ENCODE) || name.starts_with(JSON_DECODE)
        || name.starts_with(TERM_ENCODE) || name.starts_with(TERM_DECODE)
        || name.starts_with(UCT_ENCODE) || name.starts_with(UCT_DECODE) || name.starts_with(UCT_DECODE_DEFAULT)
        || name.starts_with(UCT_TERM_EQ) || name.starts_with(UCT_IOLIST_SIZE) || name.starts_with(UCT_IOLIST_BIN)
}
pub fn codec_name(kind: &str, shape: &S) -> Result<String, String> {
    let prefix = match kind {
        "to_json" => JSON_ENCODE,
        "from_json" => JSON_DECODE,
        "to_term" => TERM_ENCODE,
        "from_term" => TERM_DECODE,
        "uct_encode" => UCT_ENCODE,
        "uct_decode" => UCT_DECODE,
        "uct_decode_default" => UCT_DECODE_DEFAULT,
        "term_eq" => UCT_TERM_EQ,
        "iolist_size" => UCT_IOLIST_SIZE,
        "iolist_to_binary" => UCT_IOLIST_BIN,
        _ => return Err("unknown codec kind".into()),
    };
    if matches!(kind, "to_json" | "from_json") {
        validate_json_shape(shape, 0)?;
    }
    encoded_name(prefix, &encode(shape))
}
pub fn is_owned(name: &str) -> bool {
    name.starts_with(OWNED_PACK) || name.starts_with(OWNED_UNPACK)
}
pub fn owned_name(shape: &S, unpack: bool) -> Result<String, String> {
    encoded_name(if unpack { OWNED_UNPACK } else { OWNED_PACK }, &encode(shape))
}
impl Operation {
    fn owned(self) -> bool { matches!(self, Self::OwnedPack | Self::OwnedUnpack) }
    fn unpack(self) -> bool { matches!(self, Self::Unpack | Self::OwnedUnpack) }
}
fn encode(s: &S) -> J {
    match s {
        S::I64 => json!(["i"]),
        S::U64 => json!(["u"]),
        S::Narrow(kind) => json!(["int", kind.name()]),
        S::Float(kind) => json!(["float", kind.name()]),
        S::Wide(kind) => json!(["wide", kind.name()]),
        S::Char => json!(["char"]),
        S::Bool => json!(["b"]),
        S::Text => json!(["t"]),
        S::HeapText => json!(["s"]),
        S::Atom => json!(["atom"]),
        S::Binary => json!(["x"]),
        S::Vector(c) => json!(["v", encode(c)]),
        S::Map(c) => json!(["m", encode(c)]),
        S::Array(c, n) => json!(["a", encode(c), n]),
        S::Slice(c) => json!(["l", encode(c)]),
        S::Option(c) => json!(["o", encode(c)]),
        S::Result(a, b) => json!(["r", encode(a), encode(b)]),
        S::Struct { name, fields } => json!([
            "record",
            name,
            fields
                .iter()
                .map(|(n, c)| json!([n, encode(c)]))
                .collect::<Vec<_>>()
        ]),
        S::Enum { name, variants } => json!([
            "enum",
            name,
            variants
                .iter()
                .map(|(n, c)| json!([n, c.as_ref().map(encode)]))
                .collect::<Vec<_>>()
        ]),
    }
}
fn decode(j: &J, depth: usize, nodes: &mut usize) -> Result<S, String> {
    if depth > crate::sum_layout::max_type_depth() || *nodes == 0 {
        return Err("heap schema budget exceeded".into());
    }
    *nodes -= 1;
    let a = j.as_array().ok_or("heap schema must be an array")?;
    let tag = a
        .first()
        .and_then(J::as_str)
        .ok_or("missing heap schema tag")?;
    let child = |n: usize, nodes: &mut usize| {
        decode(
            a.get(n).ok_or("missing heap schema child")?,
            depth + 1,
            nodes,
        )
        .map(Box::new)
    };
    let s = match tag {
        "i" if a.len() == 1 => S::I64,
        "int" if a.len() == 2 => S::Narrow(a[1].as_str().and_then(celc_parser::narrow::NarrowInt::from_name)
            .ok_or("invalid narrow integer heap schema")?),
        "float" if a.len() == 2 => S::Float(a[1].as_str().and_then(celc_parser::float::FloatKind::from_name)
            .ok_or("invalid floating-point heap schema")?),
        "wide" if a.len() == 2 => S::Wide(a[1].as_str().and_then(celc_parser::wide::WideInt::from_name)
            .ok_or("invalid 128-bit integer heap schema")?),
        "char" if a.len() == 1 => S::Char,
        "u" if a.len() == 1 => S::U64,
        "b" if a.len() == 1 => S::Bool,
        "t" if a.len() == 1 => S::Text,
        "s" if a.len() == 1 => S::HeapText,
        "atom" if a.len() == 1 => S::Atom,
        "x" if a.len() == 1 => S::Binary,
        "v" if a.len() == 2 => S::Vector(child(1, nodes)?),
        "m" if a.len() == 2 => S::Map(child(1, nodes)?),
        "l" if a.len() == 2 => S::Slice(child(1, nodes)?),
        "o" if a.len() == 2 => S::Option(child(1, nodes)?),
        "r" if a.len() == 3 => S::Result(child(1, nodes)?, child(2, nodes)?),
        "a" if a.len() == 3 => S::Array(
            child(1, nodes)?,
            a[2].as_u64().and_then(|n|usize::try_from(n).ok())
                .filter(|n|*n<=isize::MAX as usize)
                .ok_or("invalid heap array length")?,
        ),
        "record" | "enum" if a.len() == 3 => {
            let name = a[1]
                .as_str()
                .filter(|n| !n.is_empty() && n.len() <= 4096)
                .ok_or("invalid heap nominal name")?
                .to_owned();
            if ["__cel_shared_", "__cel_local_", "__cel_fn_", "__cel_callable_"]
                .iter()
                .any(|p| name.starts_with(p))
            {
                return Err("Heap payloads cannot contain capabilities or callbacks".into());
            }
            let entries = a[2]
                .as_array()
                .filter(|e| !e.is_empty() && (tag != "enum" || u32::try_from(e.len()).is_ok()))
                .ok_or("invalid heap members")?;
            let mut seen = std::collections::HashSet::new();
            let mut fields = vec![];
            let mut variants = vec![];
            for entry in entries {
                let entry = entry
                    .as_array()
                    .filter(|e| e.len() == 2)
                    .ok_or("invalid heap member")?;
                let n = entry[0]
                    .as_str()
                    .filter(|n| !n.is_empty() && n.len() <= 4096)
                    .ok_or("invalid heap member name")?
                    .to_owned();
                if !seen.insert(n.clone()) {
                    return Err("duplicate heap member".into());
                }
                if tag == "record" {
                    fields.push((n, decode(&entry[1], depth + 1, nodes)?));
                } else {
                    variants.push((
                        n,
                        if entry[1].is_null() {
                            None
                        } else {
                            Some(decode(&entry[1], depth + 1, nodes)?)
                        },
                    ));
                }
            }
            if tag == "record" {
                S::Struct { name, fields }
            } else {
                S::Enum { name, variants }
            }
        }
        _ => return Err("invalid heap schema".into()),
    };
    Ok(s)
}
pub fn name(shape: &S, unpack: bool) -> Result<String, String> {
    encoded_name(if unpack { UNPACK } else { PACK }, &encode(shape))
}
pub fn format_name(shape: &S, list_names: &[String]) -> Result<String, String> {
    encoded_name(FORMAT, &json!([encode(shape), list_names]))
}
pub fn match_name(shape: &S, list_names: &[String]) -> Result<String, String> {
    encoded_name(MATCH, &json!([encode(shape), list_names]))
}
fn encoded_name(prefix: &str, schema: &J) -> Result<String, String> {
    let bytes = serde_json::to_vec(schema).map_err(|e| e.to_string())?;
    if bytes.len() > max_schema_bytes() {
        return Err("heap schema exceeds configured descriptor budget".into());
    }
    let name = format!(
        "{}{}",
        prefix,
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    );
    Prepared::new(&name)?;
    Ok(name)
}
fn parts(name: &str) -> Result<(Operation, S, Vec<String>), String> {
    let (operation, hex) = if let Some(s) = name.strip_prefix(PACK) {
        (Operation::Pack, s)
    } else if let Some(s) = name.strip_prefix(UNPACK) {
        (Operation::Unpack, s)
    } else if let Some(s) = name.strip_prefix(FORMAT) {
        (Operation::Format, s)
    } else if let Some(s) = name.strip_prefix(MATCH) {
        (Operation::Match, s)
    } else if let Some(s) = name.strip_prefix(OWNED_PACK) {
        (Operation::OwnedPack, s)
    } else if let Some(s) = name.strip_prefix(OWNED_UNPACK) {
        (Operation::OwnedUnpack, s)
    } else if let Some(s) = name.strip_prefix(JSON_ENCODE) {
        (Operation::JsonEncode, s)
    } else if let Some(s) = name.strip_prefix(JSON_DECODE) {
        (Operation::JsonDecode, s)
    } else if let Some(s) = name.strip_prefix(TERM_ENCODE) {
        (Operation::TermEncode, s)
    } else if let Some(s) = name.strip_prefix(TERM_DECODE) {
        (Operation::TermDecode, s)
    } else if let Some(s) = name.strip_prefix(UCT_ENCODE) {
        (Operation::UctEncode, s)
    } else if let Some(s) = name.strip_prefix(UCT_DECODE) {
        (Operation::UctDecode, s)
    } else if let Some(s) = name.strip_prefix(UCT_DECODE_DEFAULT) {
        (Operation::UctDecodeDefault, s)
    } else if let Some(s) = name.strip_prefix(UCT_TERM_EQ) {
        (Operation::TermEq, s)
    } else if let Some(s) = name.strip_prefix(UCT_IOLIST_SIZE) {
        (Operation::TermIolistSize, s)
    } else if let Some(s) = name.strip_prefix(UCT_IOLIST_BIN) {
        (Operation::TermIolistBytes, s)
    } else {
        return Err("unknown heap intrinsic".into());
    };
    if hex.len() > max_schema_bytes().saturating_mul(2) || hex.len() % 2 != 0 {
        return Err("invalid heap schema encoding".into());
    }
    let bytes = hex
        .as_bytes()
        .as_chunks::<2>().0.iter()
        .map(|b| {
            let digit = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                _ => None,
            };
            Ok(digit(b[0]).ok_or("invalid heap schema hex")? * 16
                + digit(b[1]).ok_or("invalid heap schema hex")?)
        })
        .collect::<Result<Vec<u8>, &str>>()
        .map_err(str::to_owned)?;
    let json: J = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let (schema, lists) = if matches!(operation, Operation::Match | Operation::Format) {
        let [schema, names] = json.as_array().map(Vec::as_slice).ok_or("invalid pattern match schema")? else {
            return Err("invalid pattern match schema".into());
        };
        let names = names.as_array().ok_or("invalid list identities")?;
        let lists = names.iter().map(|name| name.as_str().map(str::to_owned).ok_or("invalid list identity"))
            .collect::<Result<Vec<_>, _>>()?;
        (schema, lists)
    } else { (&json, Vec::new()) };
    let mut node_budget = celc_parser::ast_budget::MAX_AST_NODES;
    let shape = decode(schema, 0, &mut node_budget)?;
    Ok((operation, shape, lists))
}
/// Process-local cells for `Owned<T>`. A handle is an index+1 into this table;
/// the payload is stored as a logical value tree, so a link copies a fixed-size
/// handle instead of re-encoding its prefix. Each cell carries the descriptor
/// digest of its payload shape: a handle minted for `Owned<Text>` must never
/// be readable through the `Owned<u64>` unpack intrinsic. Values arriving
/// from a boundary (wire decode, checkpoint restore, FFI) do not pass the
/// static type checker, so this tag is the only thing standing between a
/// mismatched handle and a value of the wrong shape.
/// Stage 0: linear ownership, no COW, no cross-boundary freezing.
/// Each cell also keeps the payload shape, not just its digest: a boundary
/// freeze only sees a carrier (`Struct{name, U64}`) and a handle, so the shape
/// stored here is what makes a portable, self-describing frozen value possible
/// without a compiler-side carrier-name registry.
/// Payload shapes are immutable and keyed by their descriptor digest. Sharing
/// them keeps `own_new` O(1): cloning a recursive `ValueShape` tree on every
/// allocation regressed the interpreter path by ~9%.
fn shape_cache() -> &'static Mutex<std::collections::HashMap<[u8; 16], Arc<S>>> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<[u8; 16], Arc<S>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
/// Cell handles occupy their own u64 namespace. The in-process JIT emits
/// `ptrtoint` of a malloc'd arena block as its handle; user-mode pointers have
/// bit 63 clear, so setting that bit on cell handles makes the two namespaces
/// provably disjoint. A boundary that receives an arena-shaped integer now
/// fails loudly instead of silently treating it as a stale index (which let a
/// JIT handle reach freeze/print/checkpoint and later crash in `inttoptr`).
/// The JIT hot path never reads this bit and is therefore untouched.
/// The tag alone is not a capability: `cell_nonce()` also mixes the slot bits
/// with a per-process secret so a guessed index cannot resolve to a live cell.
pub(crate) const CELL_HANDLE_TAG: u64 = 1 << 63;
const SLOT_MASK: u64 = 0xFFFF_FFFF;
const GEN_SHIFT: u32 = 32;
const GEN_MASK: u64 = (1u64 << 30) - 1;
const MAX_GENERATION: u32 = GEN_MASK as u32;
const MAX_CELL_SLOT: u64 = 1 << 31;
const MAX_SHAPE_CACHE_ENTRIES: usize = 4096;
const MAX_CELL_REFS: u64 = i64::MAX as u64;

/// Observable statistics for process-local `Owned<T>` and lazy `Heap<T>` cell
/// reclamation (C8 / VM-04).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OwnedStats {
    pub live: usize,
    pub capacity: usize,
    pub free: usize,
    pub allocated: u64,
    pub reclaimed: u64,
    pub peak_live: usize,
    pub lazy_live: usize,
    pub lazy_allocated: u64,
    pub lazy_reclaimed: u64,
    pub lazy_peak_live: usize,
}

/// RAII capability handle to a process-local `Owned<T>` cell.
/// Cloning retains the cell; dropping releases it and reclaims the slot
/// (bumping its generation to prevent ABA) when the last owner drops.
#[repr(transparent)]
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct OwnedHandle(u64);

impl OwnedHandle {
    pub fn raw(&self) -> u64 { self.0 }
    /// Acquire a reference to a live process-local cell from a legacy raw
    /// handle. Validate the generation and retain under the same slab lock.
    pub fn try_retain(raw: u64) -> Option<Self> {
        owned_retain_raw(raw).then(|| Self(raw))
    }
    pub(crate) fn from_raw_retained(handle: u64) -> Self { Self(handle) }
}
impl Clone for OwnedHandle {
    fn clone(&self) -> Self {
        assert!(
            owned_retain_raw(self.0),
            "OwnedHandle::clone failed to retain cell handle (stale or refcount overflow)"
        );
        Self(self.0)
    }
}
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        owned_release_raw(self.0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellKind {
    Owned,
    LazyHeap,
}

struct OwnedCell {
    kind: CellKind,
    shape: Arc<S>,
    digest: [u8; 16],
    value: V,
    refs: std::sync::atomic::AtomicU64,
}
struct CellSlot {
    generation: u32,
    cell: Option<Arc<OwnedCell>>,
}
#[derive(Default)]
struct CellTable {
    slots: Vec<CellSlot>,
    free: Vec<usize>,
    live: usize,
    allocated: u64,
    reclaimed: u64,
    peak_live: usize,
    lazy_live: usize,
    lazy_allocated: u64,
    lazy_reclaimed: u64,
    lazy_peak_live: usize,
}
const CELL_SHARD_BITS: usize = 4;
const CELL_SHARDS: usize = 1 << CELL_SHARD_BITS;
const CELL_SHARD_MASK: usize = CELL_SHARDS - 1;

#[repr(align(64))]
#[derive(Default)]
struct PaddedCellShard(Mutex<CellTable>);

#[inline]
fn thread_cell_shard() -> usize {
    static NEXT_SHARD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    thread_local! {
        static SHARD: usize = NEXT_SHARD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) & CELL_SHARD_MASK;
    }
    SHARD.try_with(|&s| s).unwrap_or(0)
}

fn owned_cell_shards() -> &'static [PaddedCellShard; CELL_SHARDS] {
    static CELLS: OnceLock<[PaddedCellShard; CELL_SHARDS]> = OnceLock::new();
    CELLS.get_or_init(|| std::array::from_fn(|_| PaddedCellShard::default()))
}

#[inline]
fn owned_cells(shard: usize) -> &'static Mutex<CellTable> {
    &owned_cell_shards()[shard & CELL_SHARD_MASK].0
}

/// Snapshot of live/reclaimed `Owned<T>` and lazy `Heap<T>` cells in this process.
pub fn owned_stats() -> OwnedStats {
    let mut out = OwnedStats::default();
    for shard in owned_cell_shards() {
        let table = shard.0.lock().unwrap_or_else(|e| e.into_inner());
        out.live += table.live;
        out.capacity += table.slots.len();
        out.free += table.free.len();
        out.allocated += table.allocated;
        out.reclaimed += table.reclaimed;
        out.peak_live += table.peak_live;
        out.lazy_live += table.lazy_live;
        out.lazy_allocated += table.lazy_allocated;
        out.lazy_reclaimed += table.lazy_reclaimed;
        out.lazy_peak_live += table.lazy_peak_live;
    }
    out
}
fn next_generation(current: u32) -> Option<u32> {
    (current > 0 && current < MAX_GENERATION).then_some(current + 1)
}
fn cell_nonce() -> u64 {
    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| {
        use std::hash::{BuildHasher, Hash, Hasher};
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        std::process::id().hash(&mut hasher);
        if let Ok(elapsed) = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
        {
            elapsed.as_nanos().hash(&mut hasher);
        }
        // Force bit 62 so a small guessed slot can never decode into a live
        // index; leave bit 63 clear because that is the namespace tag.
        (hasher.finish() & !(1u64 << 63)) | (1u64 << 62)
    })
}
fn encode_handle(shard: usize, index: usize, generation: u32) -> Result<u64, String> {
    let raw_index = (u64::try_from(index).ok())
        .and_then(|i| i.checked_shl(CELL_SHARD_BITS as u32))
        .map(|shifted| shifted | (shard as u64 & CELL_SHARD_MASK as u64));
    let slot = raw_index
        .and_then(|i| i.checked_add(1))
        .filter(|s| *s <= MAX_CELL_SLOT)
        .ok_or_else(|| "owned cell table overflow".to_string())?;
    let payload = ((u64::from(generation) & GEN_MASK) << GEN_SHIFT) | (slot & SLOT_MASK);
    Ok(CELL_HANDLE_TAG | (payload ^ cell_nonce()))
}
fn decode_handle(handle: u64) -> Result<(usize, usize, u32), String> {
    if handle & CELL_HANDLE_TAG == 0 {
        return Err("owned handle is not a local cell handle".into());
    }
    let payload = (handle & !CELL_HANDLE_TAG) ^ cell_nonce();
    if payload >> 62 != 0 {
        return Err("owned handle is not a local cell handle".into());
    }
    let slot = payload & SLOT_MASK;
    let generation = ((payload >> GEN_SHIFT) & GEN_MASK) as u32;
    if slot == 0 || slot > MAX_CELL_SLOT || generation == 0 {
        return Err("owned handle is not a local cell handle".into());
    }
    let raw_index = usize::try_from(slot - 1).map_err(|_| "owned handle out of range".to_string())?;
    let shard = raw_index & CELL_SHARD_MASK;
    let index = raw_index >> CELL_SHARD_BITS;
    Ok((shard, index, generation))
}
fn owned_retain_raw(handle: u64) -> bool {
    use std::sync::atomic::Ordering;
    let Ok((shard, index, generation)) = decode_handle(handle) else { return false; };
    let table = owned_cells(shard).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = table.slots.get(index) {
        if slot.generation == generation {
            if let Some(cell) = slot.cell.as_ref() {
                return cell
                    .refs
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        (n > 0 && n < MAX_CELL_REFS).then_some(n + 1)
                    })
                    .is_ok();
            }
        }
    }
    false
}
fn owned_release_one(handle: u64) -> Option<Arc<OwnedCell>> {
    use std::sync::atomic::Ordering;
    let Ok((shard, index, generation)) = decode_handle(handle) else { return None; };
    let mut table = owned_cells(shard).lock().unwrap_or_else(|e| e.into_inner());
    let slot = table.slots.get_mut(index)?;
    if slot.generation != generation { return None; }
    let cell = slot.cell.as_ref()?;
    let Ok(prev) = cell
        .refs
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
    else {
        return None;
    };
    if prev == 1 {
        let taken = slot.cell.take();
        if let Some(next_gen) = next_generation(slot.generation) {
            slot.generation = next_gen;
            table.free.push(index);
        } else {
            // Permanently retire slot on generation exhaustion instead of wrapping (prevents ABA).
            slot.generation = 0;
        }
        match taken.as_ref().map(|c| c.kind) {
            Some(CellKind::Owned) => {
                table.live -= 1;
                table.reclaimed += 1;
            }
            Some(CellKind::LazyHeap) => {
                table.lazy_live -= 1;
                table.lazy_reclaimed += 1;
            }
            None => {}
        }
        taken
    } else {
        None
    }
}
/// Release one reference to a cell handle. If the last owner drops, reclaims
/// the slot (bumping its generation) and iteratively drops nested handles
/// without deep Rust recursion or re-locking the cell table.
pub fn owned_release_raw(handle: u64) {
    thread_local! {
        static ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static QUEUE: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let already_active = ACTIVE.try_with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    let Ok(already_active) = already_active else {
        drop(owned_release_one(handle));
        return;
    };
    if already_active {
        if QUEUE.try_with(|q| q.borrow_mut().push(handle)).is_err() {
            drop(owned_release_one(handle));
        }
        return;
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            let _ = ACTIVE.try_with(|flag| flag.set(false));
        }
    }
    let _reset = Reset;
    let mut current = Some(handle);
    while let Some(h) = current {
        let taken = owned_release_one(h);
        drop(taken);
        current = QUEUE.try_with(|q| q.borrow_mut().pop()).ok().flatten();
    }
}
fn shared_shape_for(digest: &[u8; 16], shape: &S) -> Arc<S> {
    match shape_cache().lock() {
        Ok(mut cache) => {
            if let Some(existing) = cache.get(digest) {
                return Arc::clone(existing);
            }
            let arc = Arc::new(shape.clone());
            if cache.len() < MAX_SHAPE_CACHE_ENTRIES {
                cache.insert(*digest, Arc::clone(&arc));
            }
            arc
        }
        Err(_) => Arc::new(shape.clone()),
    }
}
fn cell_alloc_owned(kind: CellKind, shared: &Arc<S>, digest: &[u8; 16], value: V) -> Result<u64, String> {
    let shared = Arc::clone(shared);
    let shard = thread_cell_shard();
    let mut table = owned_cells(shard).lock().map_err(|_| "owned cell table poisoned".to_string())?;
    let (index, handle, from_free) = if let Some(&index) = table.free.last() {
        let generation = table.slots[index].generation;
        let handle = encode_handle(shard, index, generation)?;
        (index, handle, true)
    } else {
        let index = table.slots.len();
        let handle = encode_handle(shard, index, 1)?;
        (index, handle, false)
    };
    if from_free {
        table.free.pop();
    } else {
        table.slots.push(CellSlot { generation: 1, cell: None });
    }
    table.slots[index].cell = Some(Arc::new(OwnedCell {
        kind,
        shape: shared,
        digest: *digest,
        value,
        refs: std::sync::atomic::AtomicU64::new(1),
    }));
    match kind {
        CellKind::Owned => {
            table.live += 1;
            table.allocated += 1;
            table.peak_live = table.peak_live.max(table.live);
        }
        CellKind::LazyHeap => {
            table.lazy_live += 1;
            table.lazy_allocated += 1;
            table.lazy_peak_live = table.lazy_peak_live.max(table.lazy_live);
        }
    }
    Ok(handle)
}
fn cell_alloc_shared(kind: CellKind, shared: &Arc<S>, digest: &[u8; 16], value: &V) -> Result<u64, String> {
    // Clone value OUTSIDE the cell table lock so nested OwnedHandle::clone
    // can safely acquire the table lock without re-entrancy.
    cell_alloc_owned(kind, shared, digest, value.clone())
}
fn cell_read(handle: u64, expected: CellKind) -> Result<(Arc<S>, [u8; 16], V), String> {
    let (shard, index, generation) = decode_handle(handle)?;
    let cell = {
        let table = owned_cells(shard).lock().map_err(|_| "owned cell table poisoned".to_string())?;
        let slot = table.slots.get(index).ok_or_else(|| "owned handle is stale".to_string())?;
        if slot.generation != generation {
            return Err("owned handle is stale".into());
        }
        let cell = slot.cell.as_ref().ok_or_else(|| "owned handle is stale".to_string())?;
        if cell.kind != expected {
            return Err(match expected {
                CellKind::Owned => "owned handle kind mismatch".into(),
                CellKind::LazyHeap => "heap handle kind mismatch".into(),
            });
        }
        Arc::clone(cell)
    };
    // Clone value OUTSIDE the cell table lock so nested OwnedHandle::clone
    // never re-locks `owned_cells()`.
    Ok((Arc::clone(&cell.shape), cell.digest, cell.value.clone()))
}
fn cell_checked(
    handle: u64,
    expected: CellKind,
    expected_digest: &[u8; 16],
    mismatch_message: &str,
) -> Result<Arc<OwnedCell>, String> {
    let (shard, index, generation) = decode_handle(handle)?;
    let cell = {
        let table = owned_cells(shard).lock().map_err(|_| "owned cell table poisoned".to_string())?;
        let slot = table.slots.get(index)
            .ok_or_else(|| "owned handle out of range".to_string())?;
        if slot.generation != generation {
            return Err("owned handle is stale".into());
        }
        let cell = slot.cell.as_ref()
            .ok_or_else(|| "owned handle is stale".to_string())?;
        if cell.kind != expected {
            return Err("owned handle kind mismatch".into());
        }
        if &cell.digest != expected_digest {
            return Err(mismatch_message.into());
        }
        Arc::clone(cell)
    };
    Ok(cell)
}
/// Consume a moved `OwnedHandle`: when this handle is the sole owner (`refs == 1`),
/// reclaim the slab slot immediately and move the payload out of `OwnedCell`
/// without cloning or touching nested `OwnedHandle` refcounts.
fn cell_take_or_clone(
    handle: OwnedHandle,
    expected: CellKind,
    expected_digest: &[u8; 16],
    mismatch_message: &str,
) -> Result<V, String> {
    use std::sync::atomic::Ordering;
    let (shard, index, generation) = decode_handle(handle.raw())?;
    let outcome = {
        let mut table = owned_cells(shard).lock().map_err(|_| "owned cell table poisoned".to_string())?;
        let slot = table.slots.get_mut(index)
            .ok_or_else(|| "owned handle out of range".to_string())?;
        if slot.generation != generation {
            return Err("owned handle is stale".into());
        }
        let cell = slot.cell.as_ref()
            .ok_or_else(|| "owned handle is stale".to_string())?;
        if cell.kind != expected {
            return Err("owned handle kind mismatch".into());
        }
        if &cell.digest != expected_digest {
            return Err(mismatch_message.into());
        }
        if cell.refs.load(Ordering::Acquire) == 1 {
            let taken = slot.cell.take().unwrap();
            if let Some(next_gen) = next_generation(slot.generation) {
                slot.generation = next_gen;
                table.free.push(index);
            } else {
                slot.generation = 0;
            }
            match taken.kind {
                CellKind::Owned => {
                    table.live -= 1;
                    table.reclaimed += 1;
                }
                CellKind::LazyHeap => {
                    table.lazy_live -= 1;
                    table.lazy_reclaimed += 1;
                }
            }
            Ok(taken)
        } else {
            Err(Arc::clone(cell))
        }
    };
    match outcome {
        Ok(taken) => {
            std::mem::forget(handle);
            match Arc::try_unwrap(taken) {
                Ok(owned_cell) => Ok(owned_cell.value),
                Err(arc) => Ok(arc.value.clone()),
            }
        }
        Err(shared) => {
            let cloned = shared.value.clone();
            drop(handle);
            Ok(cloned)
        }
    }
}
/// Local execution path (`own_new`): mint a handle for a logical value.
pub(crate) fn owned_alloc(shape: &S, digest: &[u8; 16], value: &V) -> Result<u64, String> {
    let shared = shared_shape_for(digest, shape);
    cell_alloc_shared(CellKind::Owned, &shared, digest, value)
}
/// Boundary path (freeze): read a cell without consuming it. Freezing is a
/// snapshot, so both the original handle and its clones stay valid.
pub(crate) fn owned_cell(handle: u64) -> Result<(Arc<S>, [u8; 16], V), String> {
    cell_read(handle, CellKind::Owned)
}
/// Interpreter lazy `Heap<T>` path: read a process-local lazy heap node.
pub(crate) fn lazy_heap_cell(handle: u64) -> Result<(Arc<S>, [u8; 16], V), String> {
    cell_read(handle, CellKind::LazyHeap)
}
/// Read the cloned runtime value stored inside a process-local lazy `Heap<T>` handle.
pub fn read_lazy_heap_value(handle: u64) -> Result<V, String> {
    cell_read(handle, CellKind::LazyHeap).map(|(_, _, value)| value)
}
/// Materialize a process-local lazy `Heap<T>` handle into canonical portable
/// wire bytes (bit-for-bit identical to eager `heap_codec::Prepared::execute`).
pub fn materialize_heap_bytes(handle: u64) -> Result<Vec<u8>, String> {
    const MAX_MATERIALIZE_DEPTH: usize = 4096;
    thread_local! {
        static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let current = DEPTH.with(|d| {
        let next = d.get() + 1;
        d.set(next);
        next
    });
    let _guard = Guard;
    if current > MAX_MATERIALIZE_DEPTH {
        return Err("lazy heap materialization depth exceeded".into());
    }
    let (shape, digest, value) = lazy_heap_cell(handle)?;
    value_wire::encode_digested(shape.as_ref(), &digest, &value).map_err(|e| e.0)
}
/// Inverse of `owned_name`: recover the payload shape from a frozen container.
pub(crate) fn owned_shape_from_name(name: &str) -> Result<S, String> {
    let (operation, shape, _) = parts(name)?;
    if !matches!(operation, Operation::OwnedPack) { return Err("frozen carrier has no pack shape".into()); }
    Ok(shape)
}
fn owned_execute(unpack: bool, shared_shape: &Arc<S>, digest: &[u8; 16], value: &V) -> Result<V, String> {
    if unpack {
        let handle = match value {
            V::Owned(h) => h.raw(),
            V::U64(raw) => *raw,
            _ => return Err("owned handle must be u64".into()),
        };
        return cell_checked(handle, CellKind::Owned, digest, "owned handle shape mismatch").map(|c| c.value.clone());
    }
    let handle = cell_alloc_shared(CellKind::Owned, shared_shape, digest, value)?;
    Ok(V::Owned(OwnedHandle::from_raw_retained(handle)))
}
/// Resolved operation and exact logical descriptor, prepared before executing
/// the intrinsic. Keep it with the program or reuse it within an ABI call.
pub struct Prepared {
    operation: Operation,
    shape: S,
    shared_shape: Arc<S>,
    digest: [u8; 16],
    /// A `Heap<Owned<U>>` payload is encoded straight into bytes by
    /// `encode_digested`, which bypasses `value_wire::encode` and would leak a
    /// process-local cell handle into a portable node. When the payload itself
    /// contains a carrier, freeze it into the self-describing wire shape and
    /// key the node by *that* shape's identity instead. `None` is the ordinary
    /// data-only case and keeps the encoded bytes bit-identical to before.
    wire: Option<(S, [u8; 16])>,
    lists: Vec<String>,
    signature: Signature,
}

impl Prepared {
    pub fn new(name: &str) -> Result<Self, String> {
        let (operation, shape, lists) = parts(name)?;
        let digest = value_wire::descriptor_digest(
            value_wire::descriptor(&shape).map_err(|error| error.0)?.as_bytes(),
        );
        // Only Heap pack/unpack can embed a carrier in a portable byte node.
        // Owned intrinsics stay entirely process-local; Match compares logical
        // values in place and is a separate (C3) contract.
        let wire = if matches!(operation, Operation::Pack | Operation::Unpack)
            && owned_boundary::contains_carrier(&shape)
        {
            let wire_shape = owned_boundary::wire_shape(&shape);
            let wire_digest = value_wire::descriptor_digest(
                value_wire::descriptor(&wire_shape).map_err(|error| error.0)?.as_bytes(),
            );
            Some((wire_shape, wire_digest))
        } else {
            None
        };
        let (parameters, result) = match operation {
            Operation::Format => {
                let S::Struct { fields, .. } = &shape else { return Err("invalid format schema".into()); };
                let (_, args) = fields.first().ok_or("missing format argument type")?;
                (vec![S::HeapText, args.clone()], S::HeapText)
            }
            Operation::Match => (vec![shape.clone(), shape.clone()], S::Bool),
            Operation::Pack =>
                (vec![shape.clone()], S::Result(Box::new(S::Binary), Box::new(S::HeapText))),
            Operation::Unpack =>
                (vec![S::Binary], S::Result(Box::new(shape.clone()), Box::new(S::HeapText))),
            Operation::OwnedPack =>
                (vec![shape.clone()], S::Result(Box::new(S::U64), Box::new(S::HeapText))),
            Operation::OwnedUnpack =>
                (vec![S::U64], S::Result(Box::new(shape.clone()), Box::new(S::HeapText))),
            Operation::JsonEncode => (vec![shape.clone()], S::HeapText),
            Operation::JsonDecode =>
                (vec![S::HeapText], S::Result(Box::new(shape.clone()), Box::new(S::HeapText))),
            Operation::TermEncode => (vec![shape.clone()], S::Binary),
            Operation::TermDecode =>
                (vec![S::Binary], S::Result(Box::new(shape.clone()), Box::new(S::HeapText))),
            Operation::UctEncode =>
                (vec![shape.clone()], S::Result(Box::new(S::Binary), Box::new(S::HeapText))),
            Operation::UctDecode => (
                vec![S::Binary, S::Vector(Box::new(S::Atom))],
                S::Result(Box::new(shape.clone()), Box::new(S::HeapText)),
            ),
            Operation::UctDecodeDefault =>
                (vec![S::Binary], S::Result(Box::new(shape.clone()), Box::new(S::HeapText))),
            Operation::TermEq => (vec![shape.clone(), shape.clone()], S::Bool),
            Operation::TermIolistSize =>
                (vec![shape.clone()], S::Result(Box::new(S::U64), Box::new(S::HeapText))),
            Operation::TermIolistBytes =>
                (vec![shape.clone()], S::Result(Box::new(S::Binary), Box::new(S::HeapText))),
        };
        let shared_shape = shared_shape_for(&digest, &shape);
        Ok(Self { operation, shape, shared_shape, digest, wire, lists, signature: Signature { parameters, result: Some(result) } })
    }

    pub fn signature(&self) -> &Signature { &self.signature }

    /// Metadata for the native lazy-serialization fast path. The wire format
    /// and the ordinary ABI are untouched; these are read-only views of what
    /// `parts` already resolved at prepare time.
    pub fn operation_code(&self) -> u8 {
        match &self.operation {
            Operation::Pack => 0,
            Operation::Unpack => 1,
            Operation::Match => 2,
            Operation::Format => 5,
            Operation::OwnedPack => 3,
            Operation::OwnedUnpack => 4,
            Operation::JsonEncode => 6,
            Operation::JsonDecode => 7,
            Operation::TermEncode => 8,
            Operation::TermDecode => 9,
            Operation::UctEncode => 10,
            Operation::UctDecode => 11,
            Operation::UctDecodeDefault => 12,
            Operation::TermEq => 13,
            Operation::TermIolistSize => 14,
            Operation::TermIolistBytes => 15,
        }
    }
    pub fn shape(&self) -> &S { &self.shape }
    pub fn digest(&self) -> &[u8; 16] { &self.digest }
    pub fn result_shape(&self) -> Option<&S> { self.signature.result.as_ref() }

    /// Visit a resident payload outside the slab lock. The JIT can check its
    /// size before copying it. Wire-format Heap nodes use the ordinary decoder.
    pub fn with_local_payload<R>(&self, value: &V, read: impl FnOnce(&V) -> R) -> Result<R, String> {
        let (kind, handle, mismatch) = match (&self.operation, value) {
            (Operation::OwnedUnpack, V::Owned(h)) => (CellKind::Owned, h.raw(), "owned handle shape mismatch"),
            (Operation::OwnedUnpack, V::U64(h)) => (CellKind::Owned, *h, "owned handle shape mismatch"),
            (Operation::Unpack, V::Owned(h)) => (CellKind::LazyHeap, h.raw(), "heap node shape mismatch"),
            _ => return Err("invalid local heap operand".into()),
        };
        let cell = cell_checked(handle, kind, &self.digest, mismatch)?;
        Ok(read(&cell.value))
    }

    fn execute_uct(&self, args: &[&V], lazy_children: bool) -> Result<V, String> {
        enum TermChild {
            Lazy(Arc<OwnedCell>),
            Eager(V),
        }
        impl std::ops::Deref for TermChild {
            type Target = V;
            #[inline]
            fn deref(&self) -> &V {
                match self {
                    Self::Lazy(cell) => &cell.value,
                    Self::Eager(v) => v,
                }
            }
        }
        let unbox_child = |elem: &V| -> Result<TermChild, String> {
            let V::Record(fields) = elem else {
                return Err("expected Heap<Term> record".into());
            };
            let [field] = fields.as_slice() else {
                return Err("expected Heap<Term> field".into());
            };
            match field {
                V::Owned(handle) => {
                    let cell = cell_checked(handle.raw(), CellKind::LazyHeap, &self.digest, "heap node shape mismatch")?;
                    Ok(TermChild::Lazy(cell))
                }
                V::Bytes(bytes) => {
                    let decoded = value_wire::decode_digested(&self.shape, &self.digest, bytes)
                        .map_err(|e| e.0)?;
                    Ok(TermChild::Eager(decoded))
                }
                _ => Err("heap node must contain bytes or handle".into()),
            }
        };
        match self.operation {
            Operation::UctEncode => {
                let [value] = args else { return Err("uct_encode expects one Term value".into()); };
                let res = crate::codecs::term_wire::encode_term_value(value, &unbox_child);
                Ok(match res {
                    Ok(bytes) => V::Ok(Box::new(V::bytes(bytes))),
                    Err(e) => V::Err(Box::new(V::Text(e))),
                })
            }
            Operation::TermEq => {
                let [left, right] = args else { return Err("term_eq expects two Term values".into()); };
                crate::codecs::term_wire::term_value_eq(left, right, &unbox_child).map(V::Bool)
            }
            Operation::TermIolistSize | Operation::TermIolistBytes => {
                let [value] = args else { return Err("iolist expects one Term value".into()); };
                let flatten = self.operation == Operation::TermIolistBytes;
                let res = crate::codecs::term_wire::iolist_term_value(value, flatten, &unbox_child);
                Ok(match res {
                    Ok(v) => V::Ok(Box::new(v)),
                    Err(e) => V::Err(Box::new(V::Text(e))),
                })
            }
            Operation::UctDecode | Operation::UctDecodeDefault => {
                let (bytes, allowed): (&[u8], &[V]) = match (self.operation, args) {
                    (Operation::UctDecode, [V::Bytes(bytes), V::Vector { elements, .. }]) => {
                        (bytes, elements.as_slice())
                    }
                    (Operation::UctDecodeDefault, [V::Bytes(bytes)]) => (bytes, &[]),
                    _ => return Err("uct_decode expects Binary (and optional Vec<atom>)".into()),
                };
                let res = crate::codecs::term_wire::decode_term_value(bytes, allowed, &mut |child| {
                    if lazy_children {
                        let handle = cell_alloc_owned(CellKind::LazyHeap, &self.shared_shape, &self.digest, child)?;
                        Ok(V::Record(vec![V::Owned(OwnedHandle::from_raw_retained(handle))]))
                    } else {
                        let encoded = value_wire::encode_digested(&self.shape, &self.digest, &child)
                            .map_err(|e| e.0)?;
                        Ok(V::Record(vec![V::bytes(encoded)]))
                    }
                });
                Ok(match res {
                    Ok(v) => V::Ok(Box::new(v)),
                    Err(e) => V::Err(Box::new(V::Text(e))),
                })
            }
            _ => unreachable!(),
        }
    }

    pub fn execute(&self, args: &[&V]) -> Result<V, String> {
        if matches!(self.operation, Operation::UctEncode | Operation::UctDecode | Operation::UctDecodeDefault | Operation::TermEq | Operation::TermIolistSize | Operation::TermIolistBytes) {
            return self.execute_uct(args, false);
        }
        if matches!(self.operation, Operation::JsonEncode | Operation::JsonDecode | Operation::TermEncode | Operation::TermDecode) {
            let [value] = args else { return Err("codec intrinsic expects one value".into()); };
            return match self.operation {
                Operation::JsonEncode => {
                    let mut nodes = crate::value_wire::max_wire_nodes();
                    let json = value_to_json(&self.shape, value, 0, &mut nodes)?;
                    let text = serde_json::to_string(&json).map_err(|e| e.to_string())?;
                    if text.len() > crate::codecs::max_codec_bytes() {
                        return Err("encoded JSON exceeds codec byte limit".into());
                    }
                    Ok(V::Text(text))
                }
                Operation::JsonDecode => {
                    let V::Text(text) = value else { return Err("from_json expects a String".into()); };
                    let res = crate::codecs::parse(text).and_then(|json| {
                        let mut nodes = crate::value_wire::max_wire_nodes();
                        json_to_value(&self.shape, &json, 0, &mut nodes)
                    });
                    Ok(match res {
                        Ok(v) => V::Ok(Box::new(v)),
                        Err(e) => V::Err(Box::new(V::Text(e))),
                    })
                }
                Operation::TermEncode => {
                    let bytes = value_wire::encode_digested(&self.shape, &self.digest, value).map_err(|e| e.0)?;
                    Ok(V::Bytes(bytes.into()))
                }
                Operation::TermDecode => {
                    let V::Bytes(bytes) = value else { return Err("from_term expects a Binary".into()); };
                    let res = value_wire::decode_digested(&self.shape, &self.digest, bytes).map_err(|e| e.0);
                    Ok(match res {
                        Ok(v) => V::Ok(Box::new(v)),
                        Err(e) => V::Err(Box::new(V::Text(e))),
                    })
                }
                _ => unreachable!(),
            };
        }
        if self.operation == Operation::Format {
            let [V::Text(pattern), args] = args else { return Err("format expects a String template".into()); };
            return crate::format_values::format(pattern, args, &self.shape, &self.lists).map(V::Text);
        }
        if self.operation.owned() {
            let [value] = args else { return Err("owned intrinsic expects one value".into()); };
            return Ok(match owned_execute(self.operation.unpack(), &self.shared_shape, &self.digest, value) {
                Ok(value) => V::Ok(Box::new(value)),
                Err(error) => V::Err(Box::new(V::Text(error))),
            });
        }
        if matches!(self.operation, Operation::Match) {
            let [left, right] = args else { return Err("pattern match expects two values".into()); };
            return value_wire::pattern_equal(&self.shape, left, right, &self.lists).map(V::Bool).map_err(|error| error.0);
        }
        let [value] = args else { return Err("heap intrinsic expects one value".into()); };
        let result = if matches!(self.operation, Operation::Unpack) {
            match value {
                V::Bytes(bytes) => match &self.wire {
                    Some((wire_shape, wire_digest)) => {
                        // A pre-freeze Heap node used the logical descriptor
                        // and stored the bare handle. It is not recoverable.
                        if owned_boundary::legacy_carrier_bytes(&self.shape, bytes) {
                            return Err(owned_boundary::LEGACY_CARRIER_MESSAGE.into());
                        }
                        let frozen = value_wire::decode_digested(wire_shape, wire_digest, bytes)
                            .map_err(|error| error.0)?;
                        owned_boundary::thaw(&self.shape, &frozen)
                    }
                    None => value_wire::decode_digested(&self.shape, &self.digest, bytes)
                        .map_err(|error| error.0),
                },
                _ => Err("heap node must contain bytes".into()),
            }
        } else {
            match &self.wire {
                Some((_, wire_digest)) => {
                    let (frozen_shape, frozen_value) = owned_boundary::freeze(&self.shape, value)?;
                    value_wire::encode_digested(&frozen_shape, wire_digest, &frozen_value)
                        .map(V::bytes).map_err(|error| error.0)
                }
                None => value_wire::encode_digested(&self.shape, &self.digest, value)
                    .map(V::bytes).map_err(|error| error.0),
            }
        };
        Ok(match result {
            Ok(value) => V::Ok(Box::new(value)),
            Err(error) => V::Err(Box::new(V::Text(error))),
        })
    }

    /// Interpreter lazy-serialization execution path (VM-04): stores pure-data
    /// `Heap<T>` nodes in the C8 generational slab as `CellKind::LazyHeap`
    /// handles instead of eagerly re-encoding the entire subtree to portable
    /// wire bytes on every link. Wire/JSON/checkpoint boundaries materialize
    /// lazily via `materialize_heap_bytes` into bit-identical bytes.
    pub fn execute_lazy(&self, args: &[&V]) -> Result<V, String> {
        if matches!(self.operation, Operation::UctEncode | Operation::UctDecode | Operation::UctDecodeDefault | Operation::TermEq | Operation::TermIolistSize | Operation::TermIolistBytes) {
            return self.execute_uct(args, true);
        }
        if self.operation.owned()
            || matches!(self.operation, Operation::Match | Operation::Format | Operation::JsonEncode | Operation::JsonDecode | Operation::TermEncode | Operation::TermDecode)
            || self.wire.is_some()
        {
            return self.execute(args);
        }
        let [value] = args else { return Err("heap intrinsic expects one value".into()); };
        if matches!(self.operation, Operation::Pack) {
            let result = cell_alloc_shared(CellKind::LazyHeap, &self.shared_shape, &self.digest, value)
                .map(|handle| V::Owned(OwnedHandle::from_raw_retained(handle)));
            return Ok(match result {
                Ok(v) => V::Ok(Box::new(v)),
                Err(error) => V::Err(Box::new(V::Text(error))),
            });
        }
        match value {
            V::Owned(_) => {
                let result = self.with_local_payload(value, Clone::clone);
                Ok(match result {
                    Ok(v) => V::Ok(Box::new(v)),
                    Err(error) => V::Err(Box::new(V::Text(error))),
                })
            }
            V::Bytes(_) => self.execute(args),
            _ => Ok(V::Err(Box::new(V::Text("heap node must contain bytes".into())))),
        }
    }

    /// Move-aware variant of `execute_lazy` for last-use operands in the
    /// resumable VM: moves payloads into newly allocated cells without cloning,
    /// and unwraps uniquely-owned cells (`refs == 1`) in one slab lock.
    pub fn execute_lazy_owned(&self, value: V) -> Result<V, String> {
        if matches!(self.operation, Operation::UctEncode | Operation::UctDecode | Operation::UctDecodeDefault | Operation::TermEq | Operation::TermIolistSize | Operation::TermIolistBytes) {
            return self.execute_uct(&[&value], true);
        }
        if matches!(self.operation, Operation::JsonEncode | Operation::JsonDecode | Operation::TermEncode | Operation::TermDecode) {
            return self.execute(&[&value]);
        }
        if self.operation.owned() {
            if self.operation.unpack() {
                if let V::Owned(handle) = value {
                    return Ok(match cell_take_or_clone(handle, CellKind::Owned, &self.digest, "owned handle shape mismatch") {
                        Ok(v) => V::Ok(Box::new(v)),
                        Err(error) => V::Err(Box::new(V::Text(error))),
                    });
                }
                return self.execute(&[&value]);
            }
            return Ok(match cell_alloc_owned(CellKind::Owned, &self.shared_shape, &self.digest, value) {
                Ok(handle) => V::Ok(Box::new(V::Owned(OwnedHandle::from_raw_retained(handle)))),
                Err(error) => V::Err(Box::new(V::Text(error))),
            });
        }
        if matches!(self.operation, Operation::Match) || self.wire.is_some() {
            return self.execute(&[&value]);
        }
        if matches!(self.operation, Operation::Pack) {
            let result = cell_alloc_owned(CellKind::LazyHeap, &self.shared_shape, &self.digest, value)
                .map(|handle| V::Owned(OwnedHandle::from_raw_retained(handle)));
            return Ok(match result {
                Ok(v) => V::Ok(Box::new(v)),
                Err(error) => V::Err(Box::new(V::Text(error))),
            });
        }
        match value {
            V::Owned(handle) => {
                let result = cell_take_or_clone(handle, CellKind::LazyHeap, &self.digest, "heap node shape mismatch");
                Ok(match result {
                    Ok(v) => V::Ok(Box::new(v)),
                    Err(error) => V::Err(Box::new(V::Text(error))),
                })
            }
            V::Bytes(_) => self.execute(&[&value]),
            _ => Ok(V::Err(Box::new(V::Text("heap node must contain bytes".into())))),
        }
    }
}

pub fn signature(name: &str) -> Option<Signature> {
    Prepared::new(name).ok().map(|prepared| prepared.signature)
}
/// Resolving a name is several microseconds of hex, JSON and schema work, so a
/// single shape must never pay it twice. Callers that already cache within one
/// invocation (the meter) can take it from here on a miss; callers without an
/// invocation scope (a bare AOT entry point, the plain interpreter) rely on it
/// entirely.
const CACHE_LIMIT: usize = 32;
type CodecCache = Mutex<Vec<(Arc<str>, Arc<Prepared>)>>;
fn cache() -> &'static CodecCache {
    static CACHE: OnceLock<CodecCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}
pub fn prepared(name: &str) -> Result<Arc<Prepared>, String> {
    if let Ok(mut entries) = cache().lock() {
        if let Some(index) = entries.iter().position(|(existing, _)| &**existing == name) {
            let hit = Arc::clone(&entries[index].1);
            // Keep the hot shapes at the back so eviction drops the coldest.
            if index + 1 != entries.len() {
                let entry = entries.remove(index);
                entries.push(entry);
            }
            return Ok(hit);
        }
    }
    let built = Arc::new(Prepared::new(name)?);
    if let Ok(mut entries) = cache().lock() {
        if entries.len() == CACHE_LIMIT {
            entries.remove(0);
        }
        entries.push((Arc::from(name), Arc::clone(&built)));
    }
    Ok(built)
}
fn map_entry_shapes(entry: &S) -> Result<(&S, &S), String> {
    if let S::Struct { name, fields } = entry {
        if name == "__cel_map_entry"
            && fields.len() == 2
            && fields[0].0 == "key"
            && fields[1].0 == "value"
        {
            return Ok((&fields[0].1, &fields[1].1));
        }
    }
    Err("invalid Map entry shape for JSON codec".into())
}

fn validate_json_shape(shape: &S, depth: usize) -> Result<(), String> {
    if depth > crate::sum_layout::max_type_depth() {
        return Err("JSON codec type depth limit exceeded".into());
    }
    match shape {
        S::I64
        | S::U64
        | S::Narrow(_)
        | S::Float(_)
        | S::Bool
        | S::Char
        | S::Text
        | S::HeapText
        | S::Atom
        | S::Binary => Ok(()),
        S::Option(inner) | S::Vector(inner) | S::Array(inner, _) | S::Slice(inner) => {
            validate_json_shape(inner, depth + 1)
        }
        S::Map(entry) => {
            let (key_shape, val_shape) = map_entry_shapes(entry)?;
            if !matches!(key_shape, S::Text | S::HeapText) {
                return Err("JSON codec only supports Map with String keys".into());
            }
            validate_json_shape(val_shape, depth + 1)
        }
        S::Struct { fields, .. } => {
            for (_, fshape) in fields {
                validate_json_shape(fshape, depth + 1)?;
            }
            Ok(())
        }
        S::Enum { variants, .. } => {
            for (_, vshape) in variants {
                if let Some(pshape) = vshape {
                    validate_json_shape(pshape, depth + 1)?;
                }
            }
            Ok(())
        }
        S::Wide(k) => Err(format!("JSON codec does not support wide integer `{}`", k.name())),
        S::Result(_, _) => Err("JSON codec does not support Result fields".into()),
    }
}

fn value_to_json(shape: &S, v: &V, depth: usize, nodes: &mut usize) -> Result<J, String> {
    if depth > crate::sum_layout::max_type_depth() || *nodes == 0 {
        return Err("JSON codec depth or node limit exceeded".into());
    }
    *nodes -= 1;
    match (shape, v) {
        (S::I64, V::I64(n)) => Ok(J::from(*n)),
        (S::U64, V::U64(n)) => Ok(J::from(*n)),
        (S::Narrow(k), V::I64(n)) if k.signed() => Ok(J::from(*n)),
        (S::Narrow(k), V::U64(n)) if !k.signed() => Ok(J::from(*n)),
        (S::Float(_), V::Float(f)) => {
            let n = match f {
                crate::sum_layout::FloatValue::F32(b) => f64::from(f32::from_bits(*b)),
                crate::sum_layout::FloatValue::F64(b) => f64::from_bits(*b),
            };
            serde_json::Number::from_f64(n).map(J::Number).ok_or_else(|| "cannot encode non-finite float as JSON".into())
        }
        (S::Bool, V::Bool(b)) => Ok(J::Bool(*b)),
        (S::Char, V::Char(c)) => Ok(J::String(c.to_string())),
        (S::Text | S::HeapText, V::Text(s)) => Ok(J::String(s.clone())),
        (S::Atom, V::Atom(a)) => Ok(J::String(a.as_str().to_owned())),
        (S::Binary, V::Bytes(b)) => Ok(J::Array(b.iter().map(|byte| J::from(*byte)).collect())),
        (S::Option(_), V::None) => Ok(J::Null),
        (S::Option(inner), V::Some(val)) => value_to_json(inner, val, depth + 1, nodes),
        (S::Vector(elem), V::Vector { elements, .. }) => {
            let mut out = Vec::with_capacity(elements.len());
            for item in elements.as_slice() {
                out.push(value_to_json(elem, item, depth + 1, nodes)?);
            }
            Ok(J::Array(out))
        }
        (S::Array(elem, _) | S::Slice(elem), V::Array(items) | V::Slice(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(value_to_json(elem, item, depth + 1, nodes)?);
            }
            Ok(J::Array(out))
        }
        (S::Map(entry), V::Map(entries)) => {
            let (key_shape, val_shape) = map_entry_shapes(entry)?;
            if !matches!(key_shape, S::Text | S::HeapText) {
                return Err("JSON object keys in Map must be String".into());
            }
            let mut obj = serde_json::Map::new();
            for (k, val) in entries.iter() {
                let V::Text(key) = k else { return Err("JSON object keys in Map must be String".into()); };
                obj.insert(key.clone(), value_to_json(val_shape, val, depth + 1, nodes)?);
            }
            Ok(J::Object(obj))
        }
        (S::Struct { fields, .. }, V::Record(values)) => {
            if fields.len() != values.len() {
                return Err("struct field count mismatch during JSON encode".into());
            }
            let mut obj = serde_json::Map::with_capacity(fields.len());
            for ((name, fshape), fval) in fields.iter().zip(values.iter()) {
                obj.insert(name.clone(), value_to_json(fshape, fval, depth + 1, nodes)?);
            }
            Ok(J::Object(obj))
        }
        (S::Enum { variants, .. }, V::Variant { tag, payload }) => {
            let (vname, vshape) = variants.get(*tag as usize).ok_or("invalid enum variant tag")?;
            match (vshape, payload) {
                (None, None) => Ok(J::String(vname.clone())),
                (Some(pshape), Some(pval)) => {
                    let mut obj = serde_json::Map::with_capacity(1);
                    obj.insert(vname.clone(), value_to_json(pshape, pval, depth + 1, nodes)?);
                    Ok(J::Object(obj))
                }
                _ => Err("enum payload mismatch during JSON encode".into()),
            }
        }
        _ => Err("unsupported type for JSON codec".into()),
    }
}

fn json_to_value(shape: &S, j: &J, depth: usize, nodes: &mut usize) -> Result<V, String> {
    if depth > crate::sum_layout::max_type_depth() || *nodes == 0 {
        return Err("JSON codec depth or node limit exceeded".into());
    }
    *nodes -= 1;
    match shape {
        S::I64 => j.as_i64().map(V::I64).ok_or_else(|| "expected i64 in JSON".into()),
        S::U64 => j.as_u64().map(V::U64).ok_or_else(|| "expected u64 in JSON".into()),
        S::Narrow(k) => {
            let n = if k.signed() {
                j.as_i64().map(i128::from)
            } else {
                j.as_u64().map(i128::from)
            }
            .ok_or_else(|| format!("expected {} in JSON", k.name()))?;
            crate::sum_layout::narrow_literal(*k, n)
                .ok_or_else(|| format!("integer out of range for {}", k.name()))
        }
        S::Float(kind) => {
            let f = j.as_f64().ok_or("expected number in JSON")?;
            if !f.is_finite() {
                return Err("non-finite float in JSON".into());
            }
            let fv = match kind {
                crate::sum_layout::FloatKind::F32 => {
                    let f32_val = f as f32;
                    if !f32_val.is_finite() {
                        return Err("f32 overflow in JSON".into());
                    }
                    crate::sum_layout::FloatValue::F32(f32_val.to_bits())
                }
                crate::sum_layout::FloatKind::F64 => crate::sum_layout::FloatValue::F64(f.to_bits()),
            };
            Ok(V::Float(fv))
        }
        S::Bool => j.as_bool().map(V::Bool).ok_or_else(|| "expected bool in JSON".into()),
        S::Char => {
            let s = j.as_str().ok_or("expected string for char in JSON")?;
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Ok(V::Char(c)),
                _ => Err("expected single character string for char in JSON".into()),
            }
        }
        S::Text | S::HeapText => j.as_str().map(|s| V::Text(s.to_owned())).ok_or_else(|| "expected string in JSON".into()),
        S::Atom => {
            let s = j.as_str().ok_or("expected string for atom in JSON")?;
            V::atom(s).map_err(|e| format!("invalid atom: {e:?}"))
        }
        S::Binary => {
            let arr = j.as_array().ok_or("expected byte array for Binary in JSON")?;
            let limit = shape.sequence_capacity().map_err(|e| e.0)?;
            if arr.len() > limit {
                return Err("JSON Binary exceeds sequence capacity".into());
            }
            let mut bytes = Vec::with_capacity(arr.len());
            for item in arr {
                let b = item.as_u64().and_then(|n| u8::try_from(n).ok()).ok_or("expected byte (0..=255) in Binary JSON")?;
                bytes.push(b);
            }
            Ok(V::bytes(bytes))
        }
        S::Option(inner) => {
            if j.is_null() {
                Ok(V::None)
            } else {
                Ok(V::Some(Box::new(json_to_value(inner, j, depth + 1, nodes)?)))
            }
        }
        S::Vector(elem) => {
            let arr = j.as_array().ok_or("expected JSON array for Vec")?;
            let limit = shape.sequence_capacity().map_err(|e| e.0)?;
            if arr.len() > limit {
                return Err("JSON Vec exceeds sequence capacity".into());
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(json_to_value(elem, item, depth + 1, nodes)?);
            }
            let cap = out.len();
            Ok(V::Vector { elements: out.into(), capacity: cap })
        }
        S::Array(elem, expected_len) => {
            let arr = j.as_array().ok_or("expected JSON array")?;
            if arr.len() != *expected_len {
                return Err(format!("expected JSON array of length {expected_len}, got {}", arr.len()));
            }
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(json_to_value(elem, item, depth + 1, nodes)?);
            }
            Ok(V::Array(out))
        }
        S::Map(entry) => {
            let (key_shape, val_shape) = map_entry_shapes(entry)?;
            if !matches!(key_shape, S::Text | S::HeapText) {
                return Err("JSON object keys in Map must be String".into());
            }
            let obj = j.as_object().ok_or("expected JSON object for Map")?;
            let limit = shape.sequence_capacity().map_err(|e| e.0)?;
            if obj.len() > limit {
                return Err("JSON Map exceeds sequence capacity".into());
            }
            let mut map = crate::ordered_map::OrderedMap::default();
            for (k, val) in obj {
                map.put(V::Text(k.clone()), json_to_value(val_shape, val, depth + 1, nodes)?);
            }
            Ok(V::Map(map))
        }
        S::Struct { name, fields } => {
            let obj = j.as_object().ok_or_else(|| format!("expected JSON object for struct `{name}`"))?;
            let mut values = Vec::with_capacity(fields.len());
            for (fname, fshape) in fields {
                if let Some(fval) = obj.get(fname) {
                    values.push(json_to_value(fshape, fval, depth + 1, nodes)?);
                } else if matches!(fshape, S::Option(_)) {
                    // Schema evolution adapt: missing Option<T> fields default to None.
                    values.push(V::None);
                } else {
                    return Err(format!("missing required field `{fname}` in struct `{name}`"));
                }
            }
            Ok(V::Record(values))
        }
        S::Enum { name, variants } => {
            if let Some(tag_name) = j.as_str() {
                for (idx, (vname, vshape)) in variants.iter().enumerate() {
                    if vname == tag_name {
                        if vshape.is_some() {
                            return Err(format!("enum variant `{name}::{vname}` requires a payload"));
                        }
                        return Ok(V::Variant { tag: idx as u32, payload: None });
                    }
                }
                return Err(format!("unknown enum variant `{tag_name}` for `{name}`"));
            }
            if let Some(obj) = j.as_object() {
                if obj.len() != 1 {
                    return Err(format!("expected single-key JSON object for enum `{name}`"));
                }
                let (tag_name, payload_json) = obj.iter().next().unwrap();
                for (idx, (vname, vshape)) in variants.iter().enumerate() {
                    if vname == tag_name {
                        let Some(pshape) = vshape else {
                            return Err(format!("enum variant `{name}::{vname}` takes no payload"));
                        };
                        let payload = json_to_value(pshape, payload_json, depth + 1, nodes)?;
                        return Ok(V::Variant { tag: idx as u32, payload: Some(Box::new(payload)) });
                    }
                }
                return Err(format!("unknown enum variant `{tag_name}` for `{name}`"));
            }
            Err(format!("expected string or object for enum `{name}`"))
        }
        _ => Err("unsupported type for JSON codec".into()),
    }
}

pub fn execute(name: &str, args: &[&V]) -> Result<V, String> {
    Prepared::new(name)?.execute(args)
}
#[cfg(test)]
mod tests {
    use super::*;

    /// C6: the per-process nonce is stable, stays inside the 63-bit slot
    /// namespace, and makes every small guessed index decode out of range.
    #[test]
    fn cell_nonce_is_stable_and_defeats_guessed_indices() {
        assert_eq!(cell_nonce(), cell_nonce());
        assert_eq!(cell_nonce() & CELL_HANDLE_TAG, 0, "the tag bit must stay exclusive");
        assert_ne!(cell_nonce() & (1u64 << 62), 0, "a high bit must be forced");
        for slot in [0, 1, 2, 3, 16, 4096] {
            let guessed = CELL_HANDLE_TAG | slot;
            assert!(decode_handle(guessed).is_err(), "guessed slot {slot} was accepted");
        }
        assert!(decode_handle(0x0000_7ffa_1234_5678).is_err(), "arena address was accepted");
    }


    #[test]
    fn owned_slab_reuses_freed_slots_and_bumps_generation_against_aba() {
        let h1 = OwnedHandle::from_raw_retained(owned_alloc(&S::U64, &[11u8; 16], &V::U64(101)).unwrap());
        let raw1 = h1.raw();
        let (_shard1, idx1, gen1) = decode_handle(raw1).unwrap();
        assert_eq!(owned_cell(raw1).unwrap().2, V::U64(101));

        let h1_copy = h1.clone();
        drop(h1);
        assert_eq!(owned_cell(raw1).unwrap().2, V::U64(101));

        drop(h1_copy);
        assert!(owned_cell(raw1).is_err(), "dropped handle must become stale");

        let h2 = OwnedHandle::from_raw_retained(owned_alloc(&S::U64, &[11u8; 16], &V::U64(202)).unwrap());
        let raw2 = h2.raw();
        let (_shard2, idx2, gen2) = decode_handle(raw2).unwrap();
        if idx1 == idx2 {
            assert_ne!(gen2, gen1, "reused slot must bump generation to prevent ABA");
        }
        assert_ne!(raw2, raw1);
        assert!(owned_cell(raw1).is_err(), "ABA: old generation handle must remain rejected");
        assert_eq!(owned_cell(raw2).unwrap().2, V::U64(202));
        drop(h2);
        assert!(owned_cell(raw2).is_err());
    }

    #[test]
    fn owned_iterative_drop_reclaims_deep_chain_without_stack_overflow() {
        let digest = [13u8; 16];
        let mut head = OwnedHandle::from_raw_retained(owned_alloc(&S::U64, &digest, &V::U64(0)).unwrap());
        let mut handles = vec![head.raw()];
        for i in 1..=2000u64 {
            let next = owned_alloc(&S::U64, &digest, &V::Record(vec![V::U64(i), V::Owned(head)])).unwrap();
            head = OwnedHandle::from_raw_retained(next);
            handles.push(next);
        }
        assert!(handles.iter().all(|&h| owned_cell(h).is_ok()));
        drop(head);
        assert!(handles.into_iter().all(|h| owned_cell(h).is_err()));
    }

    #[test]
    fn lazy_heap_and_owned_handles_are_kind_isolated() {
        let heap_pack = Prepared::new(&name(&S::U64, false).unwrap()).unwrap();
        let heap_unpack = Prepared::new(&name(&S::U64, true).unwrap()).unwrap();
        let own_pack = Prepared::new(&owned_name(&S::U64, false).unwrap()).unwrap();
        let own_unpack = Prepared::new(&owned_name(&S::U64, true).unwrap()).unwrap();

        let V::Ok(lazy_val) = heap_pack.execute_lazy(&[&V::U64(77)]).unwrap() else { panic!() };
        let V::Ok(owned_val) = own_pack.execute_lazy(&[&V::U64(88)]).unwrap() else { panic!() };

        assert_eq!(heap_unpack.execute_lazy(&[&lazy_val]).unwrap(), V::Ok(Box::new(V::U64(77))));
        assert_eq!(own_unpack.execute_lazy(&[&owned_val]).unwrap(), V::Ok(Box::new(V::U64(88))));
        assert!(matches!(heap_unpack.execute_lazy(&[&owned_val]).unwrap(), V::Err(_)),
            "Owned handle must not unpack through Heap intrinsic");
        assert!(matches!(own_unpack.execute_lazy(&[&lazy_val]).unwrap(), V::Err(_)),
            "LazyHeap handle must not unpack through Owned intrinsic");
    }

    #[test]
    fn lazy_heap_nested_chain_materializes_bit_identical_to_eager_wire() {
        let carrier = S::Struct {
            name: "__cel_heap_chain".into(),
            fields: vec![("__cel_heap_bytes".into(), S::Binary)],
        };
        let node_shape = S::Enum {
            name: "Chain".into(),
            variants: vec![
                ("End".into(), None),
                ("Link".into(), Some(S::Struct {
                    name: "Link".into(),
                    fields: vec![("v".into(), S::U64), ("next".into(), carrier.clone())],
                })),
            ],
        };
        let pack = Prepared::new(&name(&node_shape, false).unwrap()).unwrap();
        let unpack = Prepared::new(&name(&node_shape, true).unwrap()).unwrap();

        let mut eager = {
            let V::Ok(b) = pack.execute(&[&V::Variant { tag: 0, payload: None }]).unwrap() else { panic!() };
            *b
        };
        let mut lazy = {
            let V::Ok(h) = pack.execute_lazy(&[&V::Variant { tag: 0, payload: None }]).unwrap() else { panic!() };
            *h
        };
        for i in 1..=16u64 {
            let eager_node = V::Variant {
                tag: 1,
                payload: Some(Box::new(V::Record(vec![V::U64(i), V::Record(vec![eager])]))),
            };
            let lazy_node = V::Variant {
                tag: 1,
                payload: Some(Box::new(V::Record(vec![V::U64(i), V::Record(vec![lazy])]))),
            };
            let V::Ok(b) = pack.execute(&[&eager_node]).unwrap() else { panic!() };
            let V::Ok(h) = pack.execute_lazy(&[&lazy_node]).unwrap() else { panic!() };
            eager = *b;
            lazy = *h;
        }
        let V::Bytes(expected_bytes) = eager else { panic!() };
        let V::Owned(ref lazy_handle) = lazy else { panic!() };
        let materialized = materialize_heap_bytes(lazy_handle.raw()).unwrap();
        assert_eq!(materialized, expected_bytes, "materialized lazy chain must be bit-identical to eager wire");

        // Lazy unpack also decodes eager wire bytes seamlessly.
        let V::Ok(decoded_from_bytes) = unpack.execute_lazy(&[&V::Bytes(expected_bytes.clone())]).unwrap() else { panic!() };
        let V::Ok(decoded_from_lazy) = unpack.execute_lazy(&[&lazy]).unwrap() else { panic!() };
        assert!(value_wire::pattern_equal(&node_shape, &decoded_from_bytes, &decoded_from_lazy, &[]).unwrap());
        assert!(value_wire::pattern_equal(&S::Binary, &lazy, &V::Bytes(expected_bytes), &[]).unwrap());
    }

    #[test]
    fn lazy_heap_deep_chain_reclaims_all_slots_via_c8() {
        let pair_shape = S::Struct {
            name: "Pair".into(),
            fields: vec![("v".into(), S::U64), ("next".into(), S::Option(Box::new(S::Binary)))],
        };
        let pack = Prepared::new(&name(&pair_shape, false).unwrap()).unwrap();
        let mut head: Option<V> = None;
        let mut handles = Vec::new();
        for i in 0..2000u64 {
            let next_field = match head.take() {
                None => V::None,
                Some(h) => V::Some(Box::new(h)),
            };
            let node = V::Record(vec![V::U64(i), next_field]);
            let V::Ok(h) = pack.execute_lazy(&[&node]).unwrap() else { panic!() };
            let V::Owned(handle) = h.as_ref() else { panic!() };
            handles.push(handle.raw());
            head = Some(*h);
        }
        assert!(handles.iter().all(|&h| lazy_heap_cell(h).is_ok()));
        drop(head);
        assert!(handles.into_iter().all(|h| lazy_heap_cell(h).is_err()));
    }

    /// C6 regression: handles minted with the nonce still resolve, and the
    /// encoding never leaks the raw table index.
    #[test]
    fn nonced_cell_handles_round_trip_without_exposing_the_index() {
        let handle = owned_alloc(&S::U64, &[7u8; 16], &V::U64(42)).unwrap();
        assert_ne!(handle & CELL_HANDLE_TAG, 0);
        assert_ne!(handle & !CELL_HANDLE_TAG, 1, "raw index leaked into the handle");
        let (shape, digest, value) = owned_cell(handle).unwrap();
        assert_eq!(*shape, S::U64);
        assert_eq!(digest, [7u8; 16]);
        assert_eq!(value, V::U64(42));
        let second = owned_alloc(&S::U64, &[7u8; 16], &V::U64(43)).unwrap();
        assert_ne!(handle, second, "two allocations must mint distinct handles");
        assert_eq!(owned_cell(second).unwrap().2, V::U64(43));
    }

    #[test]
    fn typed_heap_codec_signature_cannot_be_overridden() {
        use crate::nested::{self, BasicBlock, Exit, Function, Op, Reg};
        let name = name(&S::U64, false).unwrap();
        let result = S::Result(Box::new(S::Binary), Box::new(S::HeapText));
        let spoofed = Signature {
            parameters: vec![S::HeapText],
            result: Some(result.clone()),
        };
        let function = Function {
            name: "spoofed_heap_call".into(),
            file: None,
            locations: vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
            signature: spoofed.clone(),
            parameters: vec![Reg(0)],
            kinds: vec![S::HeapText, result],
            blocks: vec![BasicBlock {
                operations: vec![Op::Call {
                    dest: Reg(1),
                    name: name.clone(),
                    args: vec![Reg(0)],
                }],
                exit: Some(Exit::Return(Reg(1))), fault_target: None,
            }],
            captures: vec![],
            recoverable: false,
        };
        let signatures = [
            (name, spoofed),
            (function.name.clone(), function.signature.clone()),
        ]
        .into_iter()
        .collect();
        let error = nested::verify(&function, &signatures).unwrap_err();
        assert!(error.0.contains("argument type mismatch"), "{error:?}");
    }
    #[test]
    fn typed_heap_codec_preserves_bits_and_rejects_other_schemas() {
        let name = name(&S::U64, false).unwrap();
        let boxed = execute(&name, &[&V::U64(u64::MAX)]).unwrap();
        let V::Ok(bytes) = boxed else { panic!() };
        assert_eq!(
            execute(&super::name(&S::U64, true).unwrap(), &[&bytes]).unwrap(),
            V::Ok(Box::new(V::U64(u64::MAX)))
        );
        assert!(matches!(
            execute(&super::name(&S::I64, true).unwrap(), &[&bytes]).unwrap(),
            V::Err(_)
        ));
    }
    #[test]
    fn typed_heap_codec_rejects_malformed_schemas_and_capabilities() {
        for n in [
            "__cel_heap_wire_pack_ff",
            "__cel_heap_wire_unpack_0",
            "__cel_heap_wire_unpack_00",
        ] {
            assert!(signature(n).is_none());
        }
        let hidden = S::Struct {
            name: "__cel_shared_ref_fake".into(),
            fields: vec![("id".into(), S::U64)],
        };
        assert!(name(&hidden, false).is_err());
        let callback=S::Enum{name:"__cel_callable_fixture".into(),variants:vec![("target".into(),None)]};
        assert!(name(&S::Option(Box::new(callback)),false).is_err());
    }

    #[test]
    fn legacy_heap_node_with_a_raw_handle_is_identified_and_refused() {
        let carrier = S::Struct {
            name: "__cel_owned_legacy".into(),
            fields: vec![("__cel_heap_bytes".into(), S::U64)],
        };
        let unpack = Prepared::new(&name(&carrier, true).unwrap()).unwrap();
        assert!(unpack.wire.is_some());
        // Pre-freeze Heap node: the logical descriptor digest plus a bare
        // handle, instead of a frozen UCOW container.
        let logical_digest = value_wire::descriptor_digest(
            value_wire::descriptor(&carrier).unwrap().as_bytes(),
        );
        let raw = V::Record(vec![V::U64(0x8000_0000_0000_0001)]);
        let legacy = value_wire::encode_digested(&carrier, &logical_digest, &raw).unwrap();
        let error = unpack.execute(&[&V::Bytes(legacy.into())]).unwrap_err();
        assert!(error.contains("legacy Owned"), "{error}");
    }

    #[test]
    fn data_only_heap_nodes_keep_the_exact_legacy_encoding() {
        let prepared = Prepared::new(&name(&S::U64, false).unwrap()).unwrap();
        assert!(prepared.wire.is_none(), "a data-only shape must not take the freezing path");
        let V::Ok(boxed) = prepared.execute(&[&V::U64(42)]).unwrap() else { panic!("pack") };
        let expected = value_wire::encode_digested(&S::U64, &prepared.digest, &V::U64(42)).unwrap();
        assert_eq!(boxed.as_ref(), &V::Bytes(expected.clone().into()));
        let decoded = Prepared::new(&name(&S::U64, true).unwrap()).unwrap();
        assert!(decoded.wire.is_none());
        assert_eq!(
            decoded.execute(&[&V::Bytes(expected.into())]).unwrap(),
            V::Ok(Box::new(V::U64(42)))
        );

        // Only a payload that really contains a carrier opts into freezing.
        let carrier = S::Struct {
            name: "__cel_owned_test".into(),
            fields: vec![("__cel_heap_bytes".into(), S::U64)],
        };
        assert!(Prepared::new(&name(&carrier, false).unwrap()).unwrap().wire.is_some());
    }
}

#[cfg(test)]
mod rc_safety_tests {
    use super::*;

    #[test]
    fn generation_retires_instead_of_wrapping_at_max() {
        assert_eq!(next_generation(0), None);
        assert_eq!(next_generation(1), Some(2));
        assert_eq!(next_generation(MAX_GENERATION - 1), Some(MAX_GENERATION));
        assert_eq!(next_generation(MAX_GENERATION), None);
    }

    #[test]
    fn release_and_retain_reject_stale_and_forged_handles_without_underflow() {
        let digest = [0xAB; 16];
        let raw = owned_alloc(&S::U64, &digest, &V::U64(42)).expect("alloc");
        assert!(owned_retain_raw(raw));
        owned_release_raw(raw);
        owned_release_raw(raw);
        // Stale double-release and retain must be rejected cleanly
        assert!(!owned_retain_raw(raw));
        owned_release_raw(raw);
        assert!(!owned_retain_raw(0));
        owned_release_raw(0);
    }

    #[test]
    fn sharded_cell_table_handles_concurrent_alloc_retain_drop() {
        let threads: Vec<_> = (0..4)
            .map(|tid| {
                std::thread::spawn(move || {
                    let digest = [tid as u8; 16];
                    for i in 0..2500u64 {
                        let raw = owned_alloc(&S::U64, &digest, &V::U64(i)).expect("alloc");
                        let h1 = OwnedHandle::from_raw_retained(raw);
                        let h2 = h1.clone();
                        let (_, _, val) = owned_cell(h2.raw()).expect("read");
                        assert_eq!(val, V::U64(i));
                        drop(h1);
                        drop(h2);
                        // Deterministically assert this handle's cell was reclaimed,
                        // avoiding flakiness from unrelated parallel tests on global `live`.
                        assert!(!owned_retain_raw(raw), "cell {raw} leaked after last drop");
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("thread join");
        }
    }

    #[test]
    fn heap_schema_supports_over_64_enum_variants_and_over_4096_nodes() {
        let variants = (0..300)
            .map(|i| (format!("V{i}"), if i == 299 { Some(S::I64) } else { None }))
            .collect::<Vec<_>>();
        let big_enum = S::Enum { name: "BigEnum".into(), variants };
        let encoded = name(&big_enum, false).expect("300-variant enum heap schema");
        let prepared = Prepared::new(&encoded).expect("decode 300-variant enum heap schema");
        assert_eq!(prepared.shape, big_enum);

        let fields = (0..4100).map(|i| (format!("f{i}"), S::U64)).collect::<Vec<_>>();
        let wide_struct = S::Struct { name: "WideStruct".into(), fields };
        let encoded = name(&wide_struct, false).expect("4100-field struct heap schema");
        let prepared = Prepared::new(&encoded).expect("decode 4100-field struct heap schema");
        assert_eq!(prepared.shape, wide_struct);
    }

    #[test]
    fn json_codec_roundtrips_map_and_rejects_non_string_keys_and_f32_overflow() {
        let map_shape = S::Map(Box::new(S::Struct {
            name: "__cel_map_entry".into(),
            fields: vec![("key".into(), S::HeapText), ("value".into(), S::I64)],
        }));
        let record_shape = S::Struct {
            name: "Config".into(),
            fields: vec![("scores".into(), map_shape.clone())],
        };
        let enc_name = codec_name("to_json", &record_shape).unwrap();
        let dec_name = codec_name("from_json", &record_shape).unwrap();

        let mut map = crate::ordered_map::OrderedMap::default();
        map.put(V::Text("alpha".into()), V::I64(10));
        map.put(V::Text("beta".into()), V::I64(-5));
        let original = V::Record(vec![V::Map(map)]);

        let encoded = execute(&enc_name, &[&original]).unwrap();
        let V::Text(ref json_str) = encoded else { panic!("expected JSON text"); };
        assert!(json_str.contains(r#""alpha":10"#), "{json_str}");
        assert!(json_str.contains(r#""beta":-5"#), "{json_str}");

        let decoded = execute(&dec_name, &[&encoded]).unwrap();
        assert_eq!(decoded, V::Ok(Box::new(original)));

        // Non-String Map key rejected at compile time (codec_name)
        let int_map_shape = S::Map(Box::new(S::Struct {
            name: "__cel_map_entry".into(),
            fields: vec![("key".into(), S::I64), ("value".into(), S::I64)],
        }));
        assert!(codec_name("to_json", &int_map_shape).is_err());
        assert!(codec_name("from_json", &int_map_shape).is_err());
        // Wide / Result rejected for JSON codec at compile time, still allowed for term codec
        assert!(codec_name("to_json", &S::Wide(crate::sum_layout::WideInt::I128)).is_err());
        assert!(codec_name("to_term", &S::Wide(crate::sum_layout::WideInt::I128)).is_ok());

        // f32 overflow rejected rather than silently becoming infinity
        let f32_dec = codec_name("from_json", &S::Float(crate::sum_layout::FloatKind::F32)).unwrap();
        let overflow_res = execute(&f32_dec, &[&V::Text("1e40".into())]).unwrap();
        assert!(matches!(overflow_res, V::Err(_)), "expected Err for f32 overflow, got {overflow_res:?}");
        let valid_res = execute(&f32_dec, &[&V::Text("3.5".into())]).unwrap();
        assert_eq!(
            valid_res,
            V::Ok(Box::new(V::Float(crate::sum_layout::FloatValue::F32(3.5f32.to_bits()))))
        );
    }
}
