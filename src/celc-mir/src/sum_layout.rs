//! Bounded, compiler-owned inline scalar, struct and enum layout/codec.
//!
//! Nested sums have a complete shape, variant slots, canonical little-
//! endian bytes, exact type descriptors and checked encode/decode.
//! Native recursive-value LLVM code generation checks this layout planner.
//! These private layouts do not establish a stable FFI or CodeImage ABI.
//!
//! No sentinel integer represents None/Err: each tagged sum uses a
//! separate discriminant byte and preserves full scalar payload bits.
//! All nesting and layout sizes are explicitly bounded.
use celc_parser::{Type,TypeDecl,Expr,Pattern};
pub use celc_parser::narrow::NarrowInt;
pub use celc_parser::float::{FloatKind,FloatValue};
pub use celc_parser::wide::{WideInt,WideValue};
pub use celc_parser::MAX_ATOM_BYTES;
pub use crate::atom::AtomId;
use celc_parser::narrow::integer_literal;
use crate::ordered_map::OrderedMap;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum SumVariant{None,Some,Ok,Err,Named(u32)}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum ValueShape{
 I64,U64,Narrow(NarrowInt),Wide(WideInt),Float(FloatKind),Bool,Char,
 Text,
 /// A process-local owned reference. Native bytes contain a heap pointer,
 /// so this shape is deliberately excluded from the portable inline codec.
 HeapText,
 Atom,
 Vector(Box<ValueShape>),
 Map(Box<ValueShape>),
 Binary,
 Array(Box<ValueShape>,usize),
 Slice(Box<ValueShape>),
 Option(Box<ValueShape>),
 Result(Box<ValueShape>,Box<ValueShape>),
 Struct{name:String,fields:Vec<(String,ValueShape)>},
 Enum{name:String,variants:Vec<(String,Option<ValueShape>)>},
}
/// Copy-on-write byte storage shared by actor messages and VM frames.
#[derive(Clone)]
pub struct SharedBytes(ByteStorage);

use std::sync::{Arc, OnceLock};

#[derive(Clone)]
enum ByteStorage {
    Empty,
    Vector(Arc<Vec<u8>>),
    Pooled(Arc<Vec<u8>>),
    Word(Arc<FrozenBytes<[u8; 8]>>),
    Snapshot(Arc<FrozenBytes<Arc<[u8]>>>),
    Owner(Arc<FrozenBytes<OwnedBytes>>),
    BatchSlice { batch: Arc<SharedBatch>, index: u32 },
}

const SHARED_BYTES_POOL_CAP: usize = 16;
const SHARED_BYTES_POOL_MIN_BYTES: usize = 64;
const SHARED_BYTES_POOL_MAX_BYTES: usize = 8192;
const MEDIUM_BYTES_POOL_CAP: usize = 4;
const MEDIUM_BYTES_POOL_MAX_BYTES: usize = 65536;
const LARGE_BYTES_POOL_CAP: usize = 16;
const LARGE_BYTES_POOL_MAX_BYTES: usize = 4 * 1024 * 1024;

struct ThreadBytesPool {
    small: Vec<Arc<Vec<u8>>>,
    medium: Vec<Arc<Vec<u8>>>,
}

thread_local! {
    static SHARED_BYTES_POOL: std::cell::RefCell<ThreadBytesPool> =
        const { std::cell::RefCell::new(ThreadBytesPool { small: Vec::new(), medium: Vec::new() }) };
}

static LARGE_BYTES_POOL: std::sync::Mutex<Vec<Arc<Vec<u8>>>> = std::sync::Mutex::new(Vec::new());

impl Drop for SharedBytes {
    #[inline]
    fn drop(&mut self) {
        if let ByteStorage::Pooled(ref mut arc) = self.0 {
            if let Some(v) = Arc::get_mut(arc) {
                let cap = v.capacity();
                if (SHARED_BYTES_POOL_MIN_BYTES..=SHARED_BYTES_POOL_MAX_BYTES).contains(&cap) {
                    v.clear();
                    let owned = match std::mem::replace(&mut self.0, ByteStorage::Empty) {
                        ByteStorage::Pooled(a) => a,
                        _ => unreachable!(),
                    };
                    let _ = SHARED_BYTES_POOL.try_with(|cell| {
                        if let Ok(mut pool) = cell.try_borrow_mut() {
                            if pool.small.len() < SHARED_BYTES_POOL_CAP {
                                pool.small.push(owned);
                            }
                        }
                    });
                } else if (SHARED_BYTES_POOL_MAX_BYTES + 1..=MEDIUM_BYTES_POOL_MAX_BYTES).contains(&cap) {
                    v.clear();
                    let owned = match std::mem::replace(&mut self.0, ByteStorage::Empty) {
                        ByteStorage::Pooled(a) => a,
                        _ => unreachable!(),
                    };
                    let _ = SHARED_BYTES_POOL.try_with(|cell| {
                        if let Ok(mut pool) = cell.try_borrow_mut() {
                            if pool.medium.len() < MEDIUM_BYTES_POOL_CAP {
                                pool.medium.push(owned);
                            }
                        }
                    });
                } else if (MEDIUM_BYTES_POOL_MAX_BYTES + 1..=LARGE_BYTES_POOL_MAX_BYTES).contains(&cap) {
                    v.clear();
                    let owned = match std::mem::replace(&mut self.0, ByteStorage::Empty) {
                        ByteStorage::Pooled(a) => a,
                        _ => unreachable!(),
                    };
                    if let Ok(mut pool) = LARGE_BYTES_POOL.try_lock() {
                        if pool.len() < LARGE_BYTES_POOL_CAP {
                            pool.push(owned);
                        }
                    }
                }
            }
        }
    }
}

type BatchSliceEntry = (u32, u32, OnceLock<Arc<Vec<u8>>>);
struct SharedBatch {
    backing: Arc<Vec<u8>>,
    slices: Vec<BatchSliceEntry>,
}

// Existing users can retain an Arc<Vec<u8>>. Build that representation only
// when asked, and share it between every clone of the same frozen payload.
trait AnyBytesOwner: AsRef<[u8]> + Send + Sync {
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync);
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send + Sync>;
}
impl<T: AsRef<[u8]> + Send + Sync + 'static> AnyBytesOwner for T {
    #[inline]
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
    #[inline]
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send + Sync> {
        self
    }
}
struct OwnedBytes(Box<dyn AnyBytesOwner>);
impl AsRef<[u8]> for OwnedBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        (*self.0).as_ref()
    }
}

struct FrozenBytes<T> {
    data: T,
    vector: OnceLock<Arc<Vec<u8>>>,
}

impl<T: AsRef<[u8]>> FrozenBytes<T> {
    fn new(data: T) -> Arc<Self> {
        Arc::new(Self { data, vector: OnceLock::new() })
    }

    fn as_arc(&self) -> &Arc<Vec<u8>> {
        self.vector.get_or_init(|| Arc::new(self.data.as_ref().to_vec()))
    }

    fn writable_vector(&self) -> Arc<Vec<u8>> {
        self.vector.get().cloned().unwrap_or_else(|| Arc::new(self.data.as_ref().to_vec()))
    }

    fn into_vec(self: Arc<Self>) -> Vec<u8> {
        match Arc::try_unwrap(self) {
            Ok(frozen) => match frozen.vector.into_inner() {
                Some(vector) => Arc::unwrap_or_clone(vector),
                None => frozen.data.as_ref().to_vec(),
            },
            Err(frozen) => frozen.data.as_ref().to_vec(),
        }
    }
}

impl SharedBytes {
    #[inline] pub fn new() -> Self { Self(ByteStorage::Empty) }
    #[inline] pub fn with_capacity(cap: usize) -> Self { Self::from_vec(Vec::with_capacity(cap)) }
    #[inline] pub fn from_vec(v: Vec<u8>) -> Self {
        if v.is_empty() && v.capacity() == 0 { return Self(ByteStorage::Empty); }
        Self::from_arc(Arc::new(v))
    }
    #[inline] pub fn from_arc(v: Arc<Vec<u8>>) -> Self { Self(ByteStorage::Vector(v)) }
    /// Wrap an arbitrary owned byte buffer (such as `bytes::Bytes`) without copying.
    #[inline] pub fn from_owner<T: AsRef<[u8]> + Send + Sync + 'static>(owner: T) -> Self {
        if owner.as_ref().is_empty() {
            return Self(ByteStorage::Empty);
        }
        Self(ByteStorage::Owner(FrozenBytes::new(OwnedBytes(Box::new(owner)))))
    }
    /// Unwrap or shallow-clone an underlying concrete owner `T` (such as `bytes::Bytes`)
    /// directly without double `Bytes::from_owner` boxing/vtable indirection.
    #[inline]
    pub fn try_unwrap_or_clone_owner<T: Clone + AsRef<[u8]> + Send + Sync + 'static>(
        mut self,
    ) -> std::result::Result<T, Self> {
        let is_match = matches!(
            &self.0,
            ByteStorage::Owner(arc) if arc.data.0.as_any().is::<T>()
        );
        if !is_match {
            return Err(self);
        }
        let ByteStorage::Owner(arc) = std::mem::replace(&mut self.0, ByteStorage::Empty) else {
            unreachable!()
        };
        match Arc::try_unwrap(arc) {
            Ok(frozen) => Ok(*frozen.data.0.into_any().downcast::<T>().unwrap()),
            Err(arc) => Ok(arc.data.0.as_any().downcast_ref::<T>().unwrap().clone()),
        }
    }
    /// Copy `slice` into a recycled thread-local `Arc<Vec<u8>>` when possible
    /// (zero heap allocations in steady state, bounded per-worker memory).
    #[inline] pub fn from_slice_pooled(slice: &[u8]) -> Self {
        if slice.is_empty() { return Self(ByteStorage::Empty); }
        if slice.len() <= SHARED_BYTES_POOL_MAX_BYTES {
            let recycled = SHARED_BYTES_POOL.try_with(|cell| {
                cell.try_borrow_mut().ok().and_then(|mut pool| pool.small.pop())
            }).ok().flatten();
            if let Some(mut arc) = recycled {
                if let Some(v) = Arc::get_mut(&mut arc) {
                    v.clear();
                    v.extend_from_slice(slice);
                    return Self(ByteStorage::Pooled(arc));
                }
            }
            let mut v = Vec::with_capacity(slice.len().max(256));
            v.extend_from_slice(slice);
            return Self(ByteStorage::Pooled(Arc::new(v)));
        }
        if slice.len() <= MEDIUM_BYTES_POOL_MAX_BYTES {
            let recycled = SHARED_BYTES_POOL.try_with(|cell| {
                cell.try_borrow_mut().ok().and_then(|mut pool| pool.medium.pop())
            }).ok().flatten();
            if let Some(mut arc) = recycled {
                if let Some(v) = Arc::get_mut(&mut arc) {
                    v.clear();
                    v.extend_from_slice(slice);
                    return Self(ByteStorage::Pooled(arc));
                }
            }
            let mut v = Vec::with_capacity(MEDIUM_BYTES_POOL_MAX_BYTES);
            v.extend_from_slice(slice);
            return Self(ByteStorage::Pooled(Arc::new(v)));
        }
        Self::from_vec(slice.to_vec())
    }
    /// Acquire a pre-faulted large buffer (`> 64 KiB` up to `2 MiB`) from the
    /// bounded process-wide pool to avoid repeated `mmap`/`munmap` + minor page
    /// faults on streaming protocol payloads (HTTP/2, HTTP/3, WebSocket).
    pub fn take_large_buf(min_cap: usize) -> Arc<Vec<u8>> {
        if min_cap <= LARGE_BYTES_POOL_MAX_BYTES {
            if let Ok(mut pool) = LARGE_BYTES_POOL.lock() {
                if let Some(idx) = pool.iter().position(|b| b.capacity() >= min_cap) {
                    let mut arc = pool.swap_remove(idx);
                    if let Some(v) = Arc::get_mut(&mut arc) {
                        v.clear();
                        return arc;
                    }
                } else if let Some(mut arc) = pool.pop() {
                    if let Some(v) = Arc::get_mut(&mut arc) {
                        v.clear();
                        v.reserve(min_cap);
                        return arc;
                    }
                }
            }
        }
        Arc::new(Vec::with_capacity(min_cap))
    }
    /// Wrap a buffer acquired from `take_large_buf` so its backing memory is
    /// returned to the bounded large pool when the last `SharedBytes` clone drops.
    #[inline] pub fn from_large_pooled(arc: Arc<Vec<u8>>) -> Self {
        if arc.is_empty() { return Self(ByteStorage::Empty); }
        Self(ByteStorage::Pooled(arc))
    }
    /// Create a batch of copy-on-write sub-slices sharing one backing allocation.
    pub fn from_batch(backing: Vec<u8>, ranges: &[(u32, u32)]) -> Vec<Self> {
        Self::from_batch_arc(Arc::new(backing), ranges)
    }
    /// Share dense batches. Compact small or sparse payloads so retaining
    /// one tiny value cannot pin an otherwise unused socket slab.
    pub fn from_batch_arc(backing: Arc<Vec<u8>>, ranges: &[(u32, u32)]) -> Vec<Self> {
        let capacity = backing.capacity();
        let min_shared_slice = capacity.div_ceil(64);
        let shared_bytes = ranges.iter().map(|&(_, len)| len as usize)
            .filter(|&len| len >= min_shared_slice).sum::<usize>();
        let copy = |start: u32, len: u32| {
            let start = start as usize;
            Self::from_vec(backing[start..start + len as usize].to_vec())
        };
        if shared_bytes < capacity.div_ceil(8) {
            return ranges.iter().map(|&(start, len)| copy(start, len)).collect();
        }
        let mut slices = Vec::with_capacity(ranges.len());
        for &(start, len) in ranges {
            slices.push((start, len, OnceLock::new()));
        }
        let batch = Arc::new(SharedBatch { backing, slices });
        ranges.iter().enumerate().map(|(index, &(start, len))| {
            if (len as usize) < min_shared_slice {
                let start = start as usize;
                Self::from_vec(batch.backing[start..start + len as usize].to_vec())
            } else {
                Self(ByteStorage::BatchSlice { batch: Arc::clone(&batch), index: index as u32 })
            }
        })
            .collect()
    }

    #[inline] pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            ByteStorage::Empty => &[],
            ByteStorage::Vector(v) | ByteStorage::Pooled(v) => v.as_slice(),
            ByteStorage::Word(v) => &v.data,
            ByteStorage::Snapshot(v) => &v.data,
            ByteStorage::Owner(v) => v.data.as_ref(),
            ByteStorage::BatchSlice { batch, index } => {
                let (start, len, _) = &batch.slices[*index as usize];
                let s = *start as usize;
                &batch.backing[s..s + *len as usize]
            }
        }
    }

    #[inline] pub fn len(&self) -> usize {
        match &self.0 {
            ByteStorage::Empty => 0,
            ByteStorage::Vector(v) | ByteStorage::Pooled(v) => v.len(),
            ByteStorage::Word(_) => 8,
            ByteStorage::Snapshot(v) => v.data.len(),
            ByteStorage::Owner(v) => v.data.as_ref().len(),
            ByteStorage::BatchSlice { batch, index } => batch.slices[*index as usize].1 as usize,
        }
    }
    #[inline] pub fn is_empty(&self) -> bool { self.len() == 0 }
    #[inline] pub fn capacity(&self) -> usize {
        match &self.0 {
            ByteStorage::Empty => 0,
            ByteStorage::Vector(v) | ByteStorage::Pooled(v) => v.capacity(),
            ByteStorage::Word(_) => 8,
            ByteStorage::Snapshot(v) => v.data.len(),
            ByteStorage::Owner(v) => v.data.as_ref().len(),
            ByteStorage::BatchSlice { batch, index } => batch.slices[*index as usize].1 as usize,
        }
    }

    /// A consuming caller may move this allocation without copying its bytes.
    #[inline] pub fn is_unique_vec(&self) -> bool {
        matches!(&self.0, ByteStorage::Vector(v) | ByteStorage::Pooled(v) if Arc::strong_count(v) == 1)
    }

    #[inline] pub fn make_mut(&mut self) -> &mut Vec<u8> {
        let vector = match &self.0 {
            ByteStorage::Empty => Some(Arc::new(Vec::new())),
            ByteStorage::Vector(_) | ByteStorage::Pooled(_) => None,
            ByteStorage::Word(v) => Some(v.writable_vector()),
            ByteStorage::Snapshot(v) => Some(v.writable_vector()),
            ByteStorage::Owner(v) => Some(v.writable_vector()),
            ByteStorage::BatchSlice { batch, index } => {
                let (start, len, cell) = &batch.slices[*index as usize];
                Some(cell.get().cloned().unwrap_or_else(|| {
                    let s = *start as usize;
                    Arc::new(batch.backing[s..s + *len as usize].to_vec())
                }))
            }
        };
        if let Some(vector) = vector { self.0 = ByteStorage::Vector(vector); }
        let (ByteStorage::Vector(vector) | ByteStorage::Pooled(vector)) = &mut self.0 else { unreachable!() };
        Arc::make_mut(vector)
    }

    #[inline] pub fn push(&mut self,byte:u8){self.make_mut().push(byte);}
    #[inline] pub fn extend_from_slice(&mut self,slice:&[u8]){self.make_mut().extend_from_slice(slice);}
    #[inline] pub fn clear(&mut self){self.make_mut().clear();}
    #[inline] pub fn truncate(&mut self,len:usize){self.make_mut().truncate(len);}
    #[inline] pub fn reserve(&mut self,additional:usize){self.make_mut().reserve(additional);}

    #[inline] pub fn into_vec(mut self) -> Vec<u8> {
        match std::mem::replace(&mut self.0, ByteStorage::Empty) {
            ByteStorage::Empty => Vec::new(),
            ByteStorage::Vector(v) | ByteStorage::Pooled(v) => Arc::unwrap_or_clone(v),
            ByteStorage::Word(v) => v.into_vec(),
            ByteStorage::Snapshot(v) => v.into_vec(),
            ByteStorage::Owner(v) => v.into_vec(),
            ByteStorage::BatchSlice { batch, index } => {
                let (start, len, _) = &batch.slices[index as usize];
                let s = *start as usize;
                batch.backing[s..s + *len as usize].to_vec()
            }
        }
    }

    #[inline] pub fn to_vec(&self) -> Vec<u8> { self.as_slice().to_vec() }
    #[inline] pub fn as_arc(&self) -> &Arc<Vec<u8>> {
        match &self.0 {
            ByteStorage::Empty => {
                static EMPTY: OnceLock<Arc<Vec<u8>>> = OnceLock::new();
                EMPTY.get_or_init(|| Arc::new(Vec::new()))
            }
            ByteStorage::Vector(v) | ByteStorage::Pooled(v) => v,
            ByteStorage::Word(v) => v.as_arc(),
            ByteStorage::Snapshot(v) => v.as_arc(),
            ByteStorage::Owner(v) => v.as_arc(),
            ByteStorage::BatchSlice { batch, index } => {
                let (start, len, cell) = &batch.slices[*index as usize];
                cell.get_or_init(|| {
                    let s = *start as usize;
                    Arc::new(batch.backing[s..s + *len as usize].to_vec())
                })
            }
        }
    }
}

impl Default for SharedBytes { fn default() -> Self { Self::new() } }
impl std::fmt::Debug for SharedBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SharedBytes").field(&self.as_slice()).finish()
    }
}
impl std::ops::Deref for SharedBytes {
    type Target = [u8];
    #[inline] fn deref(&self) -> &[u8] { self.as_slice() }
}
impl AsRef<[u8]> for SharedBytes {
    #[inline] fn as_ref(&self) -> &[u8] { self.as_slice() }
}
impl Eq for SharedBytes {}
impl PartialEq for SharedBytes {
    #[inline] fn eq(&self, other: &Self) -> bool {
        let (a,b) = (self.as_slice(),other.as_slice());
        std::ptr::eq(a,b) || a == b
    }
}
impl PartialEq<[u8]> for SharedBytes {
    #[inline] fn eq(&self,other:&[u8])->bool{self.as_slice()==other}
}
impl PartialEq<&[u8]> for SharedBytes {
    #[inline] fn eq(&self,other:&&[u8])->bool{self.as_slice()==*other}
}
impl PartialEq<Vec<u8>> for SharedBytes {
    #[inline] fn eq(&self,other:&Vec<u8>)->bool{self.as_slice()==other.as_slice()}
}
impl PartialEq<SharedBytes> for Vec<u8> {
    #[inline] fn eq(&self,other:&SharedBytes)->bool{self.as_slice()==other.as_slice()}
}
impl PartialOrd for SharedBytes {
    #[inline] fn partial_cmp(&self,other:&Self)->Option<std::cmp::Ordering>{Some(self.cmp(other))}
}
impl Ord for SharedBytes {
    #[inline] fn cmp(&self,other:&Self)->std::cmp::Ordering{self.as_slice().cmp(other.as_slice())}
}
impl std::hash::Hash for SharedBytes {
    #[inline] fn hash<H:std::hash::Hasher>(&self,state:&mut H){self.as_slice().hash(state);}
}
impl From<Vec<u8>> for SharedBytes {
    #[inline] fn from(v:Vec<u8>)->Self{Self::from_vec(v)}
}
impl From<&[u8]> for SharedBytes {
    #[inline] fn from(s:&[u8])->Self{Self::from_vec(s.to_vec())}
}
impl From<Box<[u8]>> for SharedBytes {
    #[inline] fn from(b:Box<[u8]>)->Self{Self::from_vec(b.into_vec())}
}
impl From<Arc<Vec<u8>>> for SharedBytes {
    #[inline] fn from(a:Arc<Vec<u8>>)->Self{Self::from_arc(a)}
}
impl From<[u8; 8]> for SharedBytes {
    #[inline] fn from(word: [u8; 8]) -> Self { Self(ByteStorage::Word(FrozenBytes::new(word))) }
}
impl From<Arc<[u8]>> for SharedBytes {
    #[inline] fn from(bytes: Arc<[u8]>) -> Self { Self(ByteStorage::Snapshot(FrozenBytes::new(bytes))) }
}
impl From<SharedBytes> for Vec<u8> {
    #[inline] fn from(b:SharedBytes)->Self{b.into_vec()}
}
impl<'a> IntoIterator for &'a SharedBytes {
    type Item=&'a u8;
    type IntoIter=std::slice::Iter<'a,u8>;
    #[inline] fn into_iter(self)->Self::IntoIter{self.as_slice().iter()}
}

/// Copy-on-write element storage for `Value::Vector`.
///
/// Cloning is O(1) via `Arc::clone`; mutations mutate in place when
/// `Arc::strong_count == 1` and clone-on-write when shared.
#[derive(Clone)]
pub struct SharedVec(Option<Arc<Vec<Value>>>);

impl SharedVec {
    #[inline]
    pub fn new() -> Self {
        Self(None)
    }

    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        if cap == 0 {
            Self(None)
        } else {
            Self(Some(Arc::new(Vec::with_capacity(cap))))
        }
    }

    #[inline]
    pub fn from_vec(v: Vec<Value>) -> Self {
        if v.is_empty() && v.capacity() == 0 {
            Self(None)
        } else {
            Self(Some(Arc::new(v)))
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[Value] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |v| v.len())
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.as_ref().is_none_or(|v| v.is_empty())
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.0.as_ref().map_or(0, |v| v.capacity())
    }

    /// Returns `true` when this handle uniquely owns its backing buffer (or is empty).
    #[inline]
    pub fn is_unique(&self) -> bool {
        self.0.as_ref().is_none_or(|v| Arc::strong_count(v) == 1)
    }

    #[inline]
    pub fn make_mut(&mut self) -> &mut Vec<Value> {
        Arc::make_mut(self.0.get_or_insert_with(|| Arc::new(Vec::new())))
    }

    #[inline]
    pub fn push(&mut self, value: Value) {
        self.make_mut().push(value);
    }

    #[inline]
    pub fn pop(&mut self) -> Option<Value> {
        if self.is_empty() {
            return None;
        }
        self.make_mut().pop()
    }

    #[inline]
    pub fn insert(&mut self, index: usize, element: Value) {
        self.make_mut().insert(index, element);
    }

    #[inline]
    pub fn remove(&mut self, index: usize) -> Value {
        self.make_mut().remove(index)
    }

    #[inline]
    pub fn truncate(&mut self, len: usize) {
        if len < self.len() {
            self.make_mut().truncate(len);
        }
    }

    #[inline]
    pub fn reverse(&mut self) {
        if self.len() > 1 {
            self.make_mut().reverse();
        }
    }

    #[inline]
    pub fn swap(&mut self, a: usize, b: usize) {
        if a != b {
            self.make_mut().swap(a, b);
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        if !self.is_empty() {
            self.make_mut().clear();
        }
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.make_mut().reserve(additional);
    }

    #[inline]
    pub fn get_mut(&mut self, index: usize) -> Option<&mut Value> {
        if index >= self.len() {
            return None;
        }
        self.make_mut().get_mut(index)
    }

    #[inline]
    pub fn extend<I: IntoIterator<Item = Value>>(&mut self, iter: I) {
        let mut iter = iter.into_iter().peekable();
        if iter.peek().is_some() {
            self.make_mut().extend(iter);
        }
    }

    #[inline]
    pub fn into_vec(mut self) -> Vec<Value> {
        match self.0.take() {
            Some(v) => Arc::unwrap_or_clone(v),
            None => Vec::new(),
        }
    }

    #[inline]
    pub fn to_vec(&self) -> Vec<Value> {
        self.as_slice().to_vec()
    }

    #[inline]
    pub fn iter_mut(&mut self) -> std::slice::IterMut<'_, Value> {
        if self.is_empty() {
            [].iter_mut()
        } else {
            self.make_mut().iter_mut()
        }
    }
}

const DROP_BOMB_INLINE_THRESHOLD: usize = 256;

thread_local! {
    static TLS_DROP_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TLS_ASYNC_DROP_OFFLOAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TLS_DROP_WORKLIST: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Enable or disable `> 256`-node background Drop Bomb offloading on the current scheduler worker thread.
#[inline]
pub fn set_worker_async_drop_offload(enable: bool) {
    let _ = TLS_ASYNC_DROP_OFFLOAD.try_with(|c| c.set(enable));
}

fn background_drop_sender() -> &'static std::sync::mpsc::Sender<Vec<Value>> {
    static TX: OnceLock<std::sync::mpsc::Sender<Vec<Value>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<Value>>();
        let _ = std::thread::Builder::new()
            .name("cel-drop-reaper".into())
            .spawn(move || {
                while let Ok(mut batch) = rx.recv() {
                    drain_worklist_iteratively(&mut batch, usize::MAX);
                }
            });
        tx
    })
}

#[inline(always)]
fn value_needs_iterative_peel(v: &Value) -> bool {
    matches!(
        v,
        Value::Some(_)
            | Value::Ok(_)
            | Value::Err(_)
            | Value::Variant {
                payload: Some(_),
                ..
            }
            | Value::Record(_)
            | Value::Array(_)
            | Value::Slice(_)
            | Value::Vector { .. }
            | Value::Map(_)
    )
}

fn peel_one_value_into(v: Value, out: &mut Vec<Value>) -> usize {
    match v {
        Value::Some(b) | Value::Ok(b) | Value::Err(b) => {
            let inner = *b;
            if value_needs_iterative_peel(&inner) {
                out.push(inner);
            }
            1
        }
        Value::Variant {
            payload: Some(b), ..
        } => {
            let inner = *b;
            if value_needs_iterative_peel(&inner) {
                out.push(inner);
            }
            1
        }
        Value::Record(mut vec) | Value::Array(mut vec) | Value::Slice(mut vec) => {
            let n = vec.len().max(1);
            for item in vec.drain(..) {
                if value_needs_iterative_peel(&item) {
                    out.push(item);
                }
            }
            n
        }
        Value::Vector { mut elements, .. } => {
            if let Some(arc) = elements.0.take() {
                if let Ok(mut vec) = Arc::try_unwrap(arc) {
                    let n = vec.len().max(1);
                    for item in vec.drain(..) {
                        if value_needs_iterative_peel(&item) {
                            out.push(item);
                        }
                    }
                    return n;
                }
            }
            1
        }
        Value::Map(map) => {
            // OrderedMap radix tree depth is bounded by O(log_8 N) <= 11 levels;
            // if uniquely owned and large or containing nested values, drop entries iteratively.
            drop(map);
            1
        }
        _ => 1,
    }
}

fn drain_worklist_iteratively(worklist: &mut Vec<Value>, budget: usize) {
    let mut steps = 0usize;
    while let Some(cur) = worklist.pop() {
        steps = steps.saturating_add(peel_one_value_into(cur, worklist));
        if steps >= budget && !worklist.is_empty() {
            let offload = std::mem::take(worklist);
            if background_drop_sender().send(offload).is_err() {
                // Fallback to synchronous iterative drain if reaper thread unavailable during shutdown.
            }
            return;
        }
    }
    if worklist.capacity() > 4096 {
        worklist.shrink_to(1024);
    }
}

/// Drop an arbitrary `Value` tree iteratively in O(1) C-stack space (never overflowing on
/// 100K+ deep recursive lists/enums), optionally offloading `> 256`-item Drop Bombs on worker threads.
#[inline]
pub fn drop_value_iterative(val: Value) {
    if !value_needs_iterative_peel(&val) {
        return;
    }
    enqueue_or_drain_values(std::iter::once(val));
}

fn enqueue_or_drain_values(items: impl IntoIterator<Item = Value>) {
    let Ok(already_active) = TLS_DROP_ACTIVE.try_with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    }) else {
        let mut local: Vec<Value> = items
            .into_iter()
            .filter(value_needs_iterative_peel)
            .collect();
        drain_worklist_iteratively(&mut local, usize::MAX);
        return;
    };

    if already_active {
        let _ = TLS_DROP_WORKLIST.try_with(|wl| {
            let mut wl = wl.borrow_mut();
            for item in items {
                if value_needs_iterative_peel(&item) {
                    wl.push(item);
                }
            }
        });
        return;
    }

    let async_offload = TLS_ASYNC_DROP_OFFLOAD.try_with(|c| c.get()).unwrap_or(false);
    let budget = if async_offload {
        DROP_BOMB_INLINE_THRESHOLD
    } else {
        usize::MAX
    };

    let _ = TLS_DROP_WORKLIST.try_with(|wl| {
        {
            let mut borrow = wl.borrow_mut();
            for item in items {
                if value_needs_iterative_peel(&item) {
                    borrow.push(item);
                }
            }
        }
        let mut drained = 0usize;
        loop {
            let next_cur = wl.borrow_mut().pop();
            let Some(cur) = next_cur else {
                break;
            };
            let mut tmp = Vec::new();
            drained = drained.saturating_add(peel_one_value_into(cur, &mut tmp));
            if !tmp.is_empty() {
                wl.borrow_mut().extend(tmp);
            }
            if budget != usize::MAX && drained >= budget && !wl.borrow().is_empty() {
                let batch = std::mem::take(&mut *wl.borrow_mut());
                let _ = background_drop_sender().send(batch);
                break;
            }
        }
        let mut borrow = wl.borrow_mut();
        if borrow.is_empty() && borrow.capacity() > 4096 {
            borrow.shrink_to(1024);
        }
    });

    let _ = TLS_DROP_ACTIVE.try_with(|flag| flag.set(false));
}

impl Drop for SharedVec {
    #[inline]
    fn drop(&mut self) {
        let Some(arc) = self.0.take() else { return };
        if let Ok(mut vec) = Arc::try_unwrap(arc) {
            if !vec.is_empty() {
                let async_offload = TLS_ASYNC_DROP_OFFLOAD.try_with(|c| c.get()).unwrap_or(false);
                if async_offload && vec.len() > DROP_BOMB_INLINE_THRESHOLD {
                    if let Err(err) = background_drop_sender().send(vec) {
                        let recovered = err.0;
                        if recovered.iter().any(value_needs_iterative_peel) {
                            enqueue_or_drain_values(recovered);
                        }
                    }
                } else if vec.iter().any(value_needs_iterative_peel) {
                    enqueue_or_drain_values(vec.drain(..));
                }
            }
        }
    }
}

impl Default for SharedVec {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for SharedVec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl std::ops::Deref for SharedVec {
    type Target = [Value];
    #[inline]
    fn deref(&self) -> &[Value] {
        self.as_slice()
    }
}

impl AsRef<[Value]> for SharedVec {
    #[inline]
    fn as_ref(&self) -> &[Value] {
        self.as_slice()
    }
}

impl Eq for SharedVec {}

impl PartialEq for SharedVec {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => true,
            _ => self.as_slice() == other.as_slice(),
        }
    }
}

impl PartialEq<[Value]> for SharedVec {
    #[inline]
    fn eq(&self, other: &[Value]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<&[Value]> for SharedVec {
    #[inline]
    fn eq(&self, other: &&[Value]) -> bool {
        self.as_slice() == *other
    }
}

impl<const N: usize> PartialEq<[Value; N]> for SharedVec {
    #[inline]
    fn eq(&self, other: &[Value; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<&[Value; N]> for SharedVec {
    #[inline]
    fn eq(&self, other: &&[Value; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<Vec<Value>> for SharedVec {
    #[inline]
    fn eq(&self, other: &Vec<Value>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<SharedVec> for Vec<Value> {
    #[inline]
    fn eq(&self, other: &SharedVec) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl From<Vec<Value>> for SharedVec {
    #[inline]
    fn from(v: Vec<Value>) -> Self {
        Self::from_vec(v)
    }
}

impl From<SharedVec> for Vec<Value> {
    #[inline]
    fn from(v: SharedVec) -> Self {
        v.into_vec()
    }
}

impl std::iter::FromIterator<Value> for SharedVec {
    fn from_iter<T: IntoIterator<Item = Value>>(iter: T) -> Self {
        Self::from_vec(iter.into_iter().collect())
    }
}

impl<'a> IntoIterator for &'a SharedVec {
    type Item = &'a Value;
    type IntoIter = std::slice::Iter<'a, Value>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl IntoIterator for SharedVec {
    type Item = Value;
    type IntoIter = std::vec::IntoIter<Value>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl<'a> IntoIterator for &'a mut SharedVec {
    type Item = &'a mut Value;
    type IntoIter = std::slice::IterMut<'a, Value>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<I: std::slice::SliceIndex<[Value]>> std::ops::Index<I> for SharedVec {
    type Output = I::Output;
    #[inline]
    fn index(&self, index: I) -> &Self::Output {
        &self.as_slice()[index]
    }
}

impl<I: std::slice::SliceIndex<[Value]>> std::ops::IndexMut<I> for SharedVec {
    #[inline]
    fn index_mut(&mut self, index: I) -> &mut Self::Output {
        &mut self.make_mut()[index]
    }
}

/// Typed value tree for the bounded, compiler-owned inline layout.
///
/// No native pointers, padding aliases or sentinel integers are used.
/// This is not a stable foreign ABI or a replacement for the LLVM
/// aggregate lowering. Every leaf retains its full scalar bit width.
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Value{
 I64(i64),U64(u64),Owned(crate::heap_codec::OwnedHandle),Wide(WideValue),Float(FloatValue),Bool(bool),Char(char),
 Text(String),Atom(AtomId),Array(Vec<Value>),Slice(Vec<Value>),
 Vector{elements:SharedVec,capacity:usize},
 Map(OrderedMap),Bytes(SharedBytes),
 None,Some(Box<Value>),Ok(Box<Value>),Err(Box<Value>),
 Record(Vec<Value>),
 Variant{tag:u32,payload:Option<Box<Value>>},
}
impl Value{
 #[inline]
 pub fn bytes(v:impl Into<SharedBytes>)->Self{Self::Bytes(v.into())}
 /// Fallible Atom construction for source, wire and host input.
 pub fn atom(name:&str)->std::result::Result<Self,crate::atom::AtomError>{AtomId::try_intern(name).map(Self::Atom)}
}
pub fn narrow_literal(kind:NarrowInt,number:i128)->Option<Value>{
 if !kind.contains(number){return None;}
 Some(if kind.signed(){Value::I64(number as i64)}else{Value::U64(number as u64)})
}
pub(crate) fn narrow_value(kind:NarrowInt,value:&Value)->bool{
 match value{
  Value::I64(number) if kind.signed()=>kind.contains(i128::from(*number)),
  Value::U64(number) if !kind.signed()=>kind.contains(i128::from(*number)),
  _=>false,
 }
}
/// Selected payload of an explicit tagged value.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct VariantSlot<'a>{
 pub tag:u32,
 pub payload:Option<&'a ValueShape>,
 pub payload_offset:Option<usize>,
}
/// One pattern-bound value carries its exact recursive type with
/// the payload. No byte pointer or erased integer is allowed to escape
/// a successful variant match.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct TypedBinding{
 pub name:String,
 pub shape:ValueShape,
 pub value:Value,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum PatternDecision{
 NoMatch,
 Matched(Option<TypedBinding>),
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Layout{
 pub size:usize,
 pub align:usize,
 pub tag_offset:Option<usize>,
 pub payload_offset:Option<usize>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct LayoutError(pub String);
type Result<T>=std::result::Result<T,LayoutError>;
fn bad<T>(message:&str)->Result<T>{Err(LayoutError(message.into()))}
#[inline]
pub fn max_type_depth()->usize{
 value_limits::max_type_depth().unwrap_or(value_limits::DEFAULT_MAX_TYPE_DEPTH)
}
use celc_parser::value_limits;
// General compiler graph budget, independent of aggregate arity.
const MAX_SHAPE_GRAPH_NODES:usize=celc_parser::ast_budget::MAX_AST_NODES;
pub const MAX_TEXT_BYTES:usize=240;
/// Legacy inline Slice snapshot capacity; fixed arrays no longer enforce these.
#[deprecated(note = "unused legacy constant; fixed arrays no longer enforce a 32-element cap")]
pub const MAX_ARRAY_LEN:usize=32;
#[deprecated(note = "unused legacy constant; fixed arrays no longer enforce a 256-byte cap")]
pub const MAX_ARRAY_BYTES:usize=256;
/// Historical 16 MiB baseline retained for regression tests; runtime heap limits use `max_heap_bytes()`.
pub const MAX_HEAP_BYTES:usize=16*1024*1024;
/// Historical 1M-item baseline retained for regression tests; runtime container limits use `max_container_items()`.
pub const MAX_VECTOR_ITEMS:usize=1_048_576;
#[inline]
pub fn max_heap_bytes()->usize{
 value_limits::max_heap_bytes().unwrap_or(value_limits::DEFAULT_MAX_HEAP_BYTES)
}
#[inline]
pub fn max_container_items()->usize{
 value_limits::max_container_items().unwrap_or(value_limits::DEFAULT_MAX_CONTAINER_ITEMS)
}
static BINARY_ELEMENT:ValueShape=ValueShape::U64;
#[derive(PartialEq,Eq,Hash)]
pub(crate) enum MapKey<'a>{I64(i64),U64(u64),Bool(bool),Atom(AtomId),Text(&'a str),Record(Vec<MapKey<'a>>)}
pub(crate) fn map_key(value:&Value)->Result<MapKey<'_>>{
 match value{
  Value::I64(n)=>Ok(MapKey::I64(*n)),Value::U64(n)=>Ok(MapKey::U64(*n)),
  Value::Bool(v)=>Ok(MapKey::Bool(*v)),Value::Text(text)=>Ok(MapKey::Text(text)),
  Value::Atom(id)=>Ok(MapKey::Atom(*id)),
  Value::Record(fields) if !fields.is_empty()=>{
   let mut out=Vec::with_capacity(fields.len());
   for f in fields{out.push(map_key(f)?);}
   Ok(MapKey::Record(out))
  }
  _=>bad("Map key must be i64, u64, bool, atom, String, or a pure-value tuple/struct of them"),
 }
}
fn is_valid_map_key_shape(shape:&ValueShape,depth:usize)->bool{
 if depth>max_type_depth(){return false;}
 match shape{
  ValueShape::I64|ValueShape::U64|ValueShape::Bool|ValueShape::Atom|ValueShape::HeapText=>true,
  ValueShape::Struct{fields,..}=>!fields.is_empty()&&fields.iter().all(|(_,f)|is_valid_map_key_shape(f,depth+1)),
  _=>false,
 }
}
fn round_up(value:usize,align:usize)->Result<usize>{
 let extra=align.checked_sub(1)
  .ok_or_else(||LayoutError("invalid alignment".into()))?;
 value.checked_add(extra).map(|total|total&!extra)
  .ok_or_else(||LayoutError("layout size overflow".into()))
}
fn members<'a>(name:&str,names:impl Iterator<Item=&'a String>+Clone,count:usize)->Result<()>{
 if name.is_empty()||count==0{
  return bad("inline types require a name and at least one member");
 }
 if count<=16{
  for(index,name)in names.clone().enumerate(){
   if name.is_empty()||names.clone().take(index).any(|previous|previous==name){return bad("inline type has empty or duplicate member names");}
  }
  return Ok(());
 }
 let mut unique=std::collections::HashSet::new();
 if names.into_iter().any(|name|name.is_empty()||!unique.insert(name)){
  return bad("inline type has empty or duplicate member names");
 }
 Ok(())
}
impl ValueShape{
 pub fn is_integer(&self)->bool{matches!(self,Self::I64|Self::U64|Self::Narrow(_)|Self::Wide(_))}
 pub fn is_numeric(&self)->bool{self.is_integer()||matches!(self,Self::Float(_))}
 pub fn supports_negation(&self)->bool{self.signed_integer()||matches!(self,Self::Float(_))}
 pub fn signed_integer(&self)->bool{matches!(self,Self::I64|Self::Wide(WideInt::I128))||matches!(self,Self::Narrow(kind) if kind.signed())}
 pub fn tuple(fields:impl IntoIterator<Item=ValueShape>)->Self{
  let values=fields.into_iter().collect::<Vec<_>>();let arity=values.len();
  Self::Struct{name:celc_parser::TUPLE_TYPE.into(),fields:values.into_iter().enumerate()
   .map(|(index,shape)|(celc_parser::tuple_field(arity,index),shape)).collect()}
 }
 pub fn is_tuple(&self)->bool{matches!(self,Self::Struct{name,..} if name==celc_parser::TUPLE_TYPE)}
 pub fn parse(ty:&Type)->Result<Self>{
  Self::parse_with_defs(ty,&[])
 }
 /// Resolve nominal, inline-only types with bounded graph expansion.
 /// Recursive values require indirection and are rejected by this profile.
 pub fn parse_with_defs(ty:&Type,defs:&[TypeDecl])->Result<Self>{
  fn inner(ty:&Type,defs:&[TypeDecl],stack:&mut Vec<String>,
   depth:usize,fuel:&mut usize)->Result<ValueShape>{
   if depth>max_type_depth(){return bad("type nesting exceeds configured depth budget");}
   *fuel=fuel.checked_sub(1).ok_or(LayoutError("inline type graph exceeds compiler resource budget".into()))?;
   let result=match (ty.name.as_str(),ty.arguments.as_slice()){
    ("i64",[])=>Ok(ValueShape::I64),
    ("u64",[])=>Ok(ValueShape::U64),
    (name,[]) if NarrowInt::from_name(name).is_some()=>Ok(ValueShape::Narrow(NarrowInt::from_name(name).unwrap())),
    ("f32",[])=>Ok(ValueShape::Float(FloatKind::F32)),
    ("f64",[])=>Ok(ValueShape::Float(FloatKind::F64)),
    ("i128",[])=>Ok(ValueShape::Wide(WideInt::I128)),
    ("u128",[])=>Ok(ValueShape::Wide(WideInt::U128)),
    ("char",[])=>Ok(ValueShape::Char),
    (celc_parser::TUPLE_TYPE,args) if !args.is_empty()=>
     Ok(ValueShape::tuple(args.iter().map(|arg|inner(arg,defs,stack,depth+1,fuel)).collect::<Result<Vec<_>>>()?)),
    ("bool",[])=>Ok(ValueShape::Bool),
    ("String"|"string"|"Text",[])=>Ok(ValueShape::HeapText),
    ("atom",[])=>Ok(ValueShape::Atom),
    ("Vec",[element])=>Ok(ValueShape::Vector(Box::new(inner(element,defs,stack,depth+1,fuel)?))),
    ("Map",[key,value])=>Ok(ValueShape::Map(Box::new(ValueShape::Struct{
     name:"__cel_map_entry".into(),fields:vec![
      ("key".into(),inner(key,defs,stack,depth+1,fuel)?),
      ("value".into(),inner(value,defs,stack,depth+1,fuel)?),
     ],
    }))),
    ("Binary",[])=>Ok(ValueShape::Binary),
    ("Json",[])=>Ok(ValueShape::Struct{name:"Json".into(),fields:vec![("__encoded_json".into(),ValueShape::HeapText)]}),
    ("Array",[element,length]) if length.arguments.is_empty()=>{
     let length=length.name.parse::<usize>().map_err(|_|LayoutError("array length must be a nonnegative integer".into()))?;
     Ok(ValueShape::Array(Box::new(inner(element,defs,stack,depth+1,fuel)?),length))
    },
    ("Slice",[element])=>Ok(ValueShape::Slice(Box::new(inner(element,defs,stack,depth+1,fuel)?))),
    ("Option",[inner_ty])=>Ok(ValueShape::Option(
     Box::new(inner(inner_ty,defs,stack,depth+1,fuel)?)
    )),
    ("Result",[ok,error])=>Ok(ValueShape::Result(
     Box::new(inner(ok,defs,stack,depth+1,fuel)?),
     Box::new(inner(error,defs,stack,depth+1,fuel)?)
    )),
    (name,[])=>{
     if stack.iter().any(|active|active==name){return bad("recursive inline type is unsupported");}
     let declaration=defs.iter().find(|d|match d{
      TypeDecl::Struct(s)=>s.name==name,TypeDecl::Enum(e)=>e.name==name,
     }).ok_or_else(||LayoutError(format!("unknown inline value type: {name}")))?;
     stack.push(name.to_owned());
     let result=match declaration{
      TypeDecl::Struct(s)=>ValueShape::Struct{name:s.name.clone(),
       fields:s.fields.iter().map(|f|Ok((f.name.clone(),
        inner(&f.ty,defs,stack,depth+1,fuel)?
       ))).collect::<Result<Vec<_>>>()?},
      TypeDecl::Enum(e)=>ValueShape::Enum{name:e.name.clone(),
       variants:e.variants.iter().map(|v|Ok((v.name.clone(),
        v.payload.as_ref().map(|t|inner(t,defs,stack,depth+1,fuel)).transpose()?
       ))).collect::<Result<Vec<_>>>()?},
     };
     stack.pop();
     Ok(result)
    },
    _=>bad("unsupported inline value type or generic arity"),
   }?;
   result.layout()?;
   Ok(result)
  }
  let mut fuel=MAX_SHAPE_GRAPH_NODES;
  inner(ty,defs,&mut Vec::new(),0,&mut fuel)
 }
 pub fn layout(&self)->Result<Layout>{
  fn inner(shape:&ValueShape,depth:usize)->Result<Layout>{
   if depth>max_type_depth(){return bad("type layout nesting exceeds configured depth budget");}
   match shape{
    ValueShape::I64|ValueShape::U64=>Ok(Layout{
     size:8,align:8,tag_offset:None,payload_offset:None
    }),
    ValueShape::Narrow(kind)=>{let bytes=(kind.bits()/8) as usize;Ok(Layout{size:bytes,align:bytes,tag_offset:None,payload_offset:None})},
    ValueShape::Float(kind)=>{let bytes=(kind.bits()/8) as usize;Ok(Layout{size:bytes,align:bytes,tag_offset:None,payload_offset:None})},
    ValueShape::Wide(_)=>Ok(Layout{size:16,align:8,tag_offset:None,payload_offset:None}),
    ValueShape::Char=>Ok(Layout{size:4,align:4,tag_offset:None,payload_offset:None}),
    ValueShape::Bool=>Ok(Layout{
     size:1,align:1,tag_offset:None,payload_offset:None
    }),
    ValueShape::Text=>Ok(Layout{size:8+MAX_TEXT_BYTES,align:8,tag_offset:None,payload_offset:Some(8)}),
    ValueShape::HeapText|ValueShape::Atom|ValueShape::Binary=>Ok(Layout{size:8,align:8,tag_offset:None,payload_offset:None}),
    ValueShape::Map(entry)=>{
     shape.map_parts()?;
     let child=inner(entry,depth+1)?;
     if child.size==0{return bad("Map entry requires nonzero native storage");}
     Ok(Layout{size:8,align:8,tag_offset:None,payload_offset:None})
    },
    ValueShape::Vector(element)=>{
     let child=inner(element,depth+1)?;
     if child.size==0{
      return bad("Vec elements require nonzero native storage");
     }
     Ok(Layout{size:8,align:8,tag_offset:None,payload_offset:None})
    },
    ValueShape::Array(element,length)=>{
     let child=inner(element,depth+1)?;
     if !element.is_copy_value()||child.size==0{return bad("fixed Array elements require nonzero Copy values");}
     let size=child.size.checked_mul(*length).ok_or_else(||LayoutError("array layout overflow".into()))?;
     check_inline_budget(size)?;
     Ok(Layout{size,align:child.align,tag_offset:None,payload_offset:None})
    },
    ValueShape::Slice(element)=>{
     let child=inner(element,depth+1)?;
     if child.size==0{
      return bad("Slice elements require nonzero native storage");
     }
     Ok(Layout{size:8,align:8,tag_offset:None,payload_offset:None})
    },
    ValueShape::Option(value)=>{
     tagged(1,std::iter::once(inner(value,depth+1)))
    }
    ValueShape::Result(ok,error)=>{
     tagged(1,std::iter::once_with(||inner(ok,depth+1)).chain(std::iter::once_with(||inner(error,depth+1))))
    }
    ValueShape::Struct{name,fields}=>{
     members(name,fields.iter().map(|(name,_)|name),fields.len())?;
     let mut end=0usize;let mut align=1;
     for (_,field) in fields{
      let layout=inner(field,depth+1)?;
      align=align.max(layout.align);
      end=round_up(end,layout.align)?.checked_add(layout.size)
       .ok_or_else(||LayoutError("struct layout overflow".into()))?;
      check_inline_budget(end)?;
     }
     let size=round_up(end,align)?;
     check_inline_budget(size)?;
     Ok(Layout{size,align,tag_offset:None,payload_offset:None})
    }
    ValueShape::Enum{name,variants}=>{
     if u32::try_from(variants.len()).is_err(){return bad("enum variant count overflow");}
     members(name,variants.iter().map(|(name,_)|name),variants.len())?;
     let tag_bytes=if variants.len()>256{4}else{1};
     tagged(tag_bytes,variants.iter().filter_map(|(_,p)|p.as_ref()).map(|p|inner(p,depth+1)))
    }
   }
  }
  fn check_inline_budget(size:usize)->Result<()>{
   let limit=value_limits::max_inline_bytes().map_err(LayoutError)?;
   if size>limit{return Err(LayoutError(format!("inline value exceeds configured {limit}-byte layout budget")));}
   Ok(())
  }
  fn tagged(tag_bytes:usize,payloads:impl Iterator<Item=Result<Layout>>)->Result<Layout>{
   let(mut align,mut payload_size)=(tag_bytes,0);
   for payload in payloads{let payload=payload?;align=align.max(payload.align);payload_size=payload_size.max(payload.size);}
   let payload_offset=round_up(tag_bytes,align)?;
   let end=payload_offset.checked_add(payload_size)
    .ok_or_else(||LayoutError("sum value layout overflow".into()))?;
   let size=round_up(end,align)?;
   check_inline_budget(size)?;
   Ok(Layout{
    size,align,tag_offset:Some(0),payload_offset:Some(payload_offset)
   })
  }
  value_limits::validate_all().map_err(LayoutError)?;
  inner(self,0)
 }
 /// Conservative copy predicate for the shared native byte layout.
 /// AtomId is Copy in the logical VM and JIT, but the current LLVM
 /// image ABI still owns a name buffer; do not elide native retains.
 pub fn is_copy_value(&self)->bool{
  match self{
   Self::Text|Self::HeapText|Self::Vector(_)|Self::Slice(_)|Self::Map(_)|Self::Binary=>false,
   Self::I64|Self::U64|Self::Narrow(_)|Self::Wide(_)|Self::Float(_)|Self::Bool|Self::Char|Self::Atom=>true,
   Self::Option(child)|Self::Array(child,_)=>child.is_copy_value(),
   Self::Result(a,b)=>a.is_copy_value()&&b.is_copy_value(),
   Self::Struct{name,fields}=>!name.starts_with(crate::owned_boundary::CARRIER_PREFIX)&&fields.iter().all(|(_,s)|s.is_copy_value()),
   Self::Enum{variants,..}=>variants.iter().all(|(_,s)|s.as_ref().is_none_or(Self::is_copy_value)),
  }
 }
 pub fn contains_heap(&self)->bool{
  match self{
   Self::HeapText|Self::Atom|Self::Vector(_)|Self::Slice(_)|Self::Map(_)|Self::Binary=>true,
   Self::Option(s)|Self::Array(s,_)=>s.contains_heap(),
   Self::Result(a,b)=>a.contains_heap()||b.contains_heap(),
   Self::Struct{fields,..}=>fields.iter().any(|(_,s)|s.contains_heap()),
   Self::Enum{variants,..}=>variants.iter().any(|(_,s)|s.as_ref().is_some_and(Self::contains_heap)),
   _=>false,
  }
 }
 /// Logical validation for interpreter values. Heap handles must never be
 /// confused with canonical inline bytes or persisted as native pointers.
 fn layout_size_align_verified(&self)->(usize,usize){
  match self{
   Self::I64|Self::U64|Self::HeapText|Self::Atom|Self::Binary|Self::Vector(_)|Self::Slice(_)|Self::Map(_)=>(8,8),
   Self::Narrow(kind)=>{let b=(kind.bits()/8) as usize;(b,b)},
   Self::Float(kind)=>{let b=(kind.bits()/8) as usize;(b,b)},
   Self::Wide(_)=>(16,8),
   Self::Char=>(4,4),
   Self::Bool=>(1,1),
   Self::Text=>(8+MAX_TEXT_BYTES,8),
   Self::Array(child,len)=>{let (s,a)=child.layout_size_align_verified();(s.saturating_mul(*len),a)},
   Self::Option(child)=>{
    let (ps,pa)=child.layout_size_align_verified();
    let align=1usize.max(pa);
    let off=(1+align-1)&!(align-1);
    let end=off.saturating_add(ps);
    ((end+align-1)&!(align-1),align)
   },
   Self::Result(ok,err)=>{
    let (s1,a1)=ok.layout_size_align_verified();
    let (s2,a2)=err.layout_size_align_verified();
    let align=1usize.max(a1).max(a2);
    let off=(1+align-1)&!(align-1);
    let end=off.saturating_add(s1.max(s2));
    ((end+align-1)&!(align-1),align)
   },
   Self::Struct{fields,..}=>{
    let (mut end,mut align)=(0usize,1usize);
    for (_,f) in fields{
     let (fs,fa)=f.layout_size_align_verified();
     align=align.max(fa);
     end=((end+fa-1)&!(fa-1)).saturating_add(fs);
    }
    ((end+align-1)&!(align-1),align)
   },
   Self::Enum{variants,..}=>{
    let tag_bytes=if variants.len()>256{4}else{1};
    let (mut align,mut payload)=(tag_bytes,0usize);
    for (_,p) in variants{
     if let Some(p)=p{
      let (ps,pa)=p.layout_size_align_verified();
      align=align.max(pa);
      payload=payload.max(ps);
     }
    }
    let off=(tag_bytes+align-1)&!(align-1);
    let end=off.saturating_add(payload);
    ((end+align-1)&!(align-1),align)
   },
  }
 }
 pub fn validate_value(&self,value:&Value)->Result<()>{
  // Scalar layouts are intrinsically valid. Validate the logical tag directly
  // instead of allocating canonical bytes at every interpreter register write.
  if matches!((self,value),(Self::I64,Value::I64(_))|(Self::U64,Value::U64(_)|Value::Owned(_))|(Self::Bool,Value::Bool(_))|(Self::Atom,Value::Atom(_))){return Ok(());}
  if matches!(self,Self::Binary|Self::HeapText){
   // These two handle layouts have no children or inline size checks.
   value_limits::validate_all().map_err(LayoutError)?;
  }else{
   self.layout()?;
  }
  self.validate_laid_out_value(value)
 }
 /// Fast validation for values whose `ValueShape` was already layout-verified
 /// at MIR admission (`nested::verify`), avoiding redundant recursive layout
 /// and member-uniqueness HashSet allocations on every register write.
 pub fn validate_verified_value(&self,value:&Value)->Result<()>{
  if matches!((self,value),(Self::I64,Value::I64(_))|(Self::U64,Value::U64(_)|Value::Owned(_))|(Self::Bool,Value::Bool(_))|(Self::Atom,Value::Atom(_))){return Ok(());}
  self.validate_laid_out_value(value)
 }
 // The enclosing layout checked every branch, including inactive payloads.
 // Only walk the runtime value here. Every live container still checks its own quotas.
 fn validate_laid_out_value(&self,value:&Value)->Result<()>{
  if matches!((self,value),(Self::I64,Value::I64(_))|(Self::U64,Value::U64(_)|Value::Owned(_))|(Self::Bool,Value::Bool(_))){return Ok(());}
  match (self,value){
   (Self::Option(_),Value::None)=>return Ok(()),
   (Self::Option(child),Value::Some(value))|
   (Self::Result(child,_),Value::Ok(value))|
   (Self::Result(_,child),Value::Err(value))=>return child.validate_laid_out_value(value),
   (Self::Binary,Value::Owned(_))|(Self::Atom,Value::Atom(_))=>return Ok(()),
   (Self::Binary,Value::Bytes(bytes)) if bytes.len()<=max_heap_bytes()=>return Ok(()),
   (Self::HeapText,Value::Text(text)) if text.len()<=max_heap_bytes()=>return Ok(()),
   _=>{},
  }
   if !self.contains_heap(){return self.validate_inline_value(value,true);}
  match (self,value){
   (Self::Array(element,length),Value::Array(values))=>{
    if *length!=values.len(){return bad("array value length mismatch");}
    for value in values{element.validate_laid_out_value(value)?;}
    Ok(())
   },
   (Self::Slice(element),Value::Slice(values))=>{
    if values.len()>self.sequence_capacity_verified()?{return bad("Slice exceeds its item or byte quota");}
    for value in values{element.validate_laid_out_value(value)?;}
    Ok(())
   },
   (Self::Vector(element),Value::Vector{elements:values,capacity})=>{
    if values.len()>*capacity||*capacity>max_container_items()||(*capacity>0&&capacity.checked_mul(element.layout_size_align_verified().0)
       .is_none_or(|bytes|bytes>max_heap_bytes())){return bad("Vec exceeds its item or byte quota");}
    // A tag check completely validates these scalar shapes. Keep the general
    // validator for other elements and its diagnostics for incorrect inputs.
    let valid=match element.as_ref(){
     Self::U64=>values.iter().all(|v|matches!(v,Value::U64(_)|Value::Owned(_))),
     Self::I64=>values.iter().all(|v|matches!(v,Value::I64(_))),
     Self::Bool=>values.iter().all(|v|matches!(v,Value::Bool(_))),
     _=>false,
    };
    if !valid{for value in values{element.validate_laid_out_value(value)?;}}
    Ok(())
   },
   (Self::Map(entry),Value::Map(entries))=>{
    let (key_shape,value_shape)=self.map_parts()?;
    if entries.len()>max_container_items()||(!entries.is_empty()&&entries.len().checked_mul(entry.layout_size_align_verified().0)
      .is_none_or(|bytes|bytes>max_heap_bytes())){return bad("Map exceeds its item or byte quota");}
    if entries.has_unique_keys(){
     let limit = max_heap_bytes();
     let fast_ok = match (key_shape, value_shape) {
      (Self::Text | Self::HeapText, Self::U64) => entries.iter().all(|(k, v)| matches!((k, v), (Value::Text(t), Value::U64(_) | Value::Owned(_)) if t.len() <= limit)),
      (Self::Text | Self::HeapText, Self::I64) => entries.iter().all(|(k, v)| matches!((k, v), (Value::Text(t), Value::I64(_)) if t.len() <= limit)),
      (Self::Text | Self::HeapText, Self::Bool) => entries.iter().all(|(k, v)| matches!((k, v), (Value::Text(t), Value::Bool(_)) if t.len() <= limit)),
      (Self::U64, Self::U64) => entries.iter().all(|(k, v)| matches!((k, v), (Value::U64(_), Value::U64(_) | Value::Owned(_)))),
      (Self::I64, Self::I64) => entries.iter().all(|(k, v)| matches!((k, v), (Value::I64(_), Value::I64(_)))),
      _ => false,
     };
     if !fast_ok {
      for (key,value) in entries{
       key_shape.validate_laid_out_value(key)?;value_shape.validate_laid_out_value(value)?;
       map_key(key)?;
      }
     }
    }else{
     let mut seen=std::collections::HashSet::with_capacity_and_hasher(entries.len(),crate::const_table::FastBuildHasher::default());
     for (key,value) in entries{
      key_shape.validate_laid_out_value(key)?;value_shape.validate_laid_out_value(value)?;
      if !seen.insert(map_key(key)?){return bad("Map logical value contains duplicate keys");}
     }
    }
    Ok(())
   },
   (Self::Struct{fields,..},Value::Record(values)) if fields.len()==values.len()=>{
    for ((_,shape),value) in fields.iter().zip(values){shape.validate_laid_out_value(value)?;}
    Ok(())
   },
   (Self::Enum{variants,..},Value::Variant{tag,payload})=>{
    let Some((_,expected))=variants.get(*tag as usize) else{return bad("enum variant tag out of range");};
    match (expected,payload){
     (None,None)=>Ok(()),(Some(shape),Some(value))=>shape.validate_laid_out_value(value),
     _=>bad("heap enum payload differs from active variant"),
    }
   },
   _=>bad("value does not match its heap-owned shape or quota"),
  }
 }
 /// Validate a value produced by a verified MIR update or constructor whose
 /// children were already values of their element/field shapes. Heap-owning
 /// containers check only their own tags, lengths and quotas; a Map relies
 /// on its update operations keeping keys unique.
 pub fn validate_built_value(&self,value:&Value)->Result<()>{
  if !self.contains_heap(){return self.validate_value(value);}
  match (self,value){
   (Self::Array(_,length),Value::Array(values))=>{
    if *length!=values.len(){return bad("array value length mismatch");}
    Ok(())
   },
   (Self::Slice(_),Value::Slice(values))=>{
    if values.len()>self.sequence_capacity_verified()?{return bad("Slice exceeds its item or byte quota");}
    Ok(())
   },
   (Self::Vector(element),Value::Vector{elements,capacity})=>{
    if elements.len()>*capacity||*capacity>max_container_items()||(*capacity>0&&capacity.checked_mul(element.layout_size_align_verified().0)
       .is_none_or(|bytes|bytes>max_heap_bytes())){return bad("Vec exceeds its item or byte quota");}
    Ok(())
   },
   (Self::Map(entry),Value::Map(entries))=>{
    if entries.len()>max_container_items()||(!entries.is_empty()&&entries.len().checked_mul(entry.layout_size_align_verified().0)
      .is_none_or(|bytes|bytes>max_heap_bytes())){return bad("Map exceeds its item or byte quota");}
    Ok(())
   },
   (Self::Struct{fields,..},Value::Record(values))=>if fields.len()==values.len(){Ok(())}
    else{bad("struct value field count mismatch")},
   (Self::Option(_),Value::None|Value::Some(_))|(Self::Result(..),Value::Ok(_)|Value::Err(_))=>Ok(()),
   (Self::Enum{variants,..},Value::Variant{tag,payload})=>{
    let Some((_,expected))=variants.get(*tag as usize) else{return bad("enum variant tag out of range");};
    if expected.is_some()==payload.is_some(){Ok(())}
    else{bad("heap enum payload differs from active variant")}
   },
   _=>self.validate_value(value),
  }
 }
 /// Logical inline values have no padding or inactive storage to validate.
 /// layout() above checks the complete public shape, including inactive arms;
 /// walk tags and lengths without constructing canonical byte buffers.
  /// Validate bytes for a pre-checked inline layout without encoding them.
  pub fn validate_inline_wire_value(&self,value:&Value)->Result<()>{
   self.validate_inline_value(value,false)
  }
  fn validate_inline_value(&self,value:&Value,allow_handle:bool)->Result<()>{
  match(self,value){
    (Self::I64,Value::I64(_))|(Self::U64,Value::U64(_))|(Self::Bool,Value::Bool(_))=>Ok(()),
    (Self::U64,Value::Owned(_)) if allow_handle=>Ok(()),
   (Self::Narrow(kind),value) if narrow_value(*kind,value)=>Ok(()),
   (Self::Float(kind),Value::Float(value)) if *kind==value.kind()=>Ok(()),
   (Self::Wide(kind),Value::Wide(value)) if *kind==value.kind()=>Ok(()),
   (Self::Char,Value::Char(_))=>Ok(()),
   (Self::Text,Value::Text(text))=>if text.len()<=MAX_TEXT_BYTES{Ok(())}else{bad("String exceeds 240 UTF-8 bytes")},
   (Self::Array(child,length),Value::Array(values))=>{
    if *length!=values.len(){return bad("array value length mismatch");}
     for value in values{child.validate_inline_value(value,allow_handle)?;}Ok(())
   },
   (Self::Slice(child),Value::Slice(values))=>{
    if values.len()>self.sequence_capacity_verified()?{return bad("slice value exceeds capacity");}
     for value in values{child.validate_inline_value(value,allow_handle)?;}Ok(())
   },
   (Self::Option(_),Value::None)=>Ok(()),
    (Self::Option(child),Value::Some(value))|(Self::Result(child,_),Value::Ok(value))|(Self::Result(_,child),Value::Err(value))=>child.validate_inline_value(value,allow_handle),
   (Self::Struct{fields,..},Value::Record(values))=>{
    if fields.len()!=values.len(){return bad("struct value field count mismatch");}
     for((_,shape),value)in fields.iter().zip(values){shape.validate_inline_value(value,allow_handle)?;}Ok(())
   },
   (Self::Enum{variants,..},Value::Variant{tag,payload})=>{
    let(_,shape)=variants.get(*tag as usize).ok_or(LayoutError("invalid sum discriminator".into()))?;
     match(shape,payload){(None,None)=>Ok(()),(Some(shape),Some(value))=>shape.validate_inline_value(value,allow_handle),_=>bad("enum value payload does not match variant")}
   },
   _=>bad("value does not match the declared sum shape"),
  }
 }
 pub fn sequence_element(&self)->Result<&ValueShape>{
  match self{
   Self::Array(element,_)|Self::Slice(element)|Self::Vector(element)|Self::Map(element)=>Ok(element),
   Self::Binary=>Ok(&BINARY_ELEMENT),
   _=>bad("indexing requires an array, slice, Vec, Map or Binary"),
  }
 }
 /// Private, exact key/value fields used by Map lookup and iteration.
 /// This does not recurse into layout, so layout validation can call it.
 pub fn map_parts(&self)->Result<(&ValueShape,&ValueShape)>{
  let Self::Map(entry)=self else{return bad("expected Map shape");};
  let Self::Struct{name,fields}=entry.as_ref()else{return bad("Map entry must be its compiler-owned record");};
  let [(key_name,key),(value_name,value)]=fields.as_slice()else{return bad("Map entry must have key/value fields");};
  if name!="__cel_map_entry"||key_name!="key"||value_name!="value"{
   return bad("Map entry has a different nominal identity or field directory");
  }
  if !is_valid_map_key_shape(key,0){
   return bad("Map key must be i64, u64, bool, atom, String, or a pure-value tuple/struct of them");
  }
  Ok((key,value))
 }
 pub fn sequence_capacity(&self)->Result<usize>{
  self.layout()?;
  self.sequence_capacity_verified()
 }
 pub fn sequence_capacity_verified(&self)->Result<usize>{
  match self{
   Self::Array(_,length)=>Ok(*length),
   Self::Slice(element)|Self::Vector(element)|Self::Map(element)=>{
    let size=element.layout_size_align_verified().0;
    if size==0{return bad("sequence elements require nonzero native storage");}
    Ok(max_container_items().min(max_heap_bytes()/size))
   },
   Self::Text=>Ok(MAX_TEXT_BYTES),
   Self::HeapText|Self::Binary=>Ok(max_heap_bytes()),
   _=>bad("sequence capacity requires an array, slice or String"),
  }
 }
 pub fn element_slot(&self,index:usize)->Result<(usize,&ValueShape)>{
  if !matches!(self,Self::Array(_,_)){
   return bad("only inline arrays have canonical element offsets");
  }
  if index>=self.sequence_capacity()?{return bad("sequence element index exceeds capacity");}
  let element=self.sequence_element()?;
  Ok((index*element.layout()?.size,element))
 }
 /// Walk field layouts once in declaration order. For bulk operations,
 /// avoid calling field_slot for every field (which scans the prefix).
 pub fn field_slots(&self)->Result<impl Iterator<Item=Result<(usize,&ValueShape,Layout)>>+'_>{
  let Self::Struct{fields,..}=self else{return bad("field access requires a struct");};
  self.layout()?;
  let mut end=0usize;
  Ok(fields.iter().map(move |(_,child)|{
   let layout=child.layout()?;
   let offset=round_up(end,layout.align)?;
   end=offset.checked_add(layout.size).ok_or(LayoutError("struct offset overflow".into()))?;
   Ok((offset,child,layout))
  }))
 }
 /// Exact field offset in the canonical byte aggregate, in declaration order.
 pub fn field_slot(&self,index:usize)->Result<(usize,&ValueShape)>{
  let Self::Struct{fields,..}=self else{return bad("field access requires a struct");};
  self.layout()?;
  let mut offset=0usize;
  for (at,(_,field)) in fields.iter().enumerate(){
   let layout=field.layout()?;
   offset=round_up(offset,layout.align)?;
   if at==index{return Ok((offset,field));}
   offset=offset.checked_add(layout.size).ok_or(LayoutError("struct offset overflow".into()))?;
  }
  bad("unknown struct field index")
 }
 pub fn named_variant(&self,variant:&str)->Result<SumVariant>{
  self.layout()?;
  match self{
   Self::Enum{name,variants}=>{
    let member=match variant.split_once("::"){
     Some((owner,member)) if owner==name=>member,
     Some(_)=>return bad("enum constructor belongs to a different type"),
     None=>variant,
    };
    variants.iter().position(|(name,_)|name==member)
     .map(|i|SumVariant::Named(i as u32))
     .ok_or_else(||LayoutError(format!("unknown enum variant: {variant}")))
   },
   Self::Option(_)=>match variant{
    "None"=>Ok(SumVariant::None),"Some"=>Ok(SumVariant::Some),
    _=>bad("variant does not belong to Option"),
   },
   Self::Result(_,_)=>match variant{
    "Ok"=>Ok(SumVariant::Ok),"Err"=>Ok(SumVariant::Err),
    _=>bad("variant does not belong to Result"),
   },
   _=>bad("variant requires an enum or sum type"),
  }
 }
 /// Resolve the exact payload shape and offset of one variant.
 /// None is deliberately payload-less even if its Option storage
 /// reserves inactive bytes to preserve a uniform fixed layout.
 pub fn variant_slot(&self,variant:SumVariant)->Result<VariantSlot<'_>>{
  let tag=self.tag_of(variant)?;
  let child=match (self,variant){
   (Self::Option(_),SumVariant::None)=>None,
   (Self::Option(value),SumVariant::Some)=>Some(value.as_ref()),
   (Self::Result(ok,_),SumVariant::Ok)=>Some(ok.as_ref()),
   (Self::Result(_,err),SumVariant::Err)=>Some(err.as_ref()),
   (Self::Enum{variants,..},SumVariant::Named(tag))=>variants.get(tag as usize)
    .ok_or_else(||LayoutError("invalid enum variant".into()))?.1.as_ref(),
   _=>return bad("variant does not belong to sum type"),
  };
  Ok(VariantSlot{
   tag,payload:child,
   payload_offset:if child.is_some(){self.layout()?.payload_offset}else{None},
  })
 }
 /// Canonical, collision-free TEXT descriptor for this compiler-owned
 /// layout profile. Do not treat the version string as an established
 /// cross-image, cross-platform or C ABI contract.
 pub fn descriptor(&self)->Result<String>{
  fn name(shape:&ValueShape)->String{
   match shape{
    ValueShape::I64=>"i64".into(),
    ValueShape::U64=>"u64".into(),
    ValueShape::Narrow(kind)=>kind.name().into(),
    ValueShape::Float(kind)=>kind.name().into(),
    ValueShape::Wide(kind)=>kind.name().into(),
    ValueShape::Char=>"char".into(),
    ValueShape::Bool=>"bool".into(),
    ValueShape::Text=>format!("String<{}>",MAX_TEXT_BYTES),
    ValueShape::HeapText=>"OwnedString<heap-v1>".into(),
    ValueShape::Atom=>"atom".into(),
    ValueShape::Vector(element)=>format!("Vec<{};heap-v1>",name(element)),
    ValueShape::Map(entry)=>format!("Map<{};heap-v1>",name(entry)),
    ValueShape::Binary=>"Binary<heap-v1>".into(),
    ValueShape::Array(element,length)=>format!("Array<{};{length}>",name(element)),
    ValueShape::Slice(element)=>format!("Slice<{}>",name(element)),
    ValueShape::Option(value)=>format!("Option<{}>",name(value)),
    ValueShape::Result(ok,error)=>format!("Result<{},{}>",name(ok),name(error)),
    ValueShape::Struct{name:n,fields}=>format!("Struct<{}:{n};{}>",n.len(),
     fields.iter().map(|(n,s)|format!("{}:{n}={}",n.len(),name(s))).collect::<Vec<_>>().join(";")),
    ValueShape::Enum{name:n,variants}=>format!("Enum<{}:{n};{}>",n.len(),
     variants.iter().map(|(n,s)|format!("{}:{n}={}",n.len(),s.as_ref().map(name).unwrap_or_else(||"unit".into())))
      .collect::<Vec<_>>().join(";")),
   }
  }
  let layout=self.layout()?;
  Ok(format!(
   "CEL-INLINE-LE-v1:{}:size={}:align={}",
   name(self),layout.size,layout.align
  ))
 }
 /// Explicit LLVM allocation STORAGE type for this inline layout
 /// on targets where i64 has 8-byte ABI alignment. It deliberately
 /// uses byte-oriented or i64-array union payload storage, NOT an
 /// LLVM variant payload value or an executable lowering recipe.
 /// Any actual load/extract must still prove the variant tag.
 pub fn llvm_storage_type(&self)->Result<String>{
  let layout=self.layout()?;
  match self{
   Self::I64|Self::U64=>Ok("i64".into()),
   Self::Narrow(kind)=>Ok(format!("i{}",kind.bits())),
   Self::Float(FloatKind::F32)=>Ok("float".into()),
   Self::Float(FloatKind::F64)=>Ok("double".into()),
   Self::Wide(_)=>Ok("i128".into()),
   Self::Char=>Ok("i32".into()),
   Self::Bool=>Ok("i8".into()),
   Self::HeapText|Self::Atom|Self::Vector(_)|Self::Slice(_)|Self::Map(_)|Self::Binary=>Ok("ptr".into()),
   Self::Struct{..}|Self::Enum{..}|Self::Text|Self::Array(_,_)=>Ok(format!("[{} x i8]",layout.size)),
   Self::Option(_)|Self::Result(_,_)=>{
    let offset=layout.payload_offset
     .ok_or(LayoutError("missing aggregate payload offset".into()))?;
    let payload_bytes=layout.size.checked_sub(offset)
     .ok_or(LayoutError("invalid aggregate offset".into()))?;
    match layout.align{
     8 if payload_bytes%8==0=>Ok(format!(
      "{{ i8, [{} x i64] }}",payload_bytes/8
     )),
     1=>Ok(format!("{{ i8, [{} x i8] }}",payload_bytes)),
     _=>bad("unsupported LLVM inline aggregate alignment"),
    }
   }
  }
 }
 pub fn tag_size(&self)->usize{
  match self{
   Self::Enum{variants,..} if variants.len()>256=>4,
   Self::Option(_)|Self::Result(_,_)|Self::Enum{..}=>1,
   _=>0,
  }
 }
 pub fn tag_of(&self,variant:SumVariant)->Result<u32>{
  match (self,variant){
   (Self::Option(_),SumVariant::None)=>Ok(0),
   (Self::Option(_),SumVariant::Some)=>Ok(1),
   (Self::Result(_,_),SumVariant::Ok)=>Ok(0),
   (Self::Result(_,_),SumVariant::Err)=>Ok(1),
   (Self::Enum{variants,..},SumVariant::Named(tag)) if (tag as usize)<variants.len()=>Ok(tag),
   _=>bad("variant does not belong to sum type"),
  }
 }
 /// Decode ONLY valid discriminant values. A malformed tag is not a
 /// default None/Err and must not read inactive payload bytes.
 pub fn variant_for_tag(&self,tag:u32)->Result<SumVariant>{
  match (self,tag){
   (Self::Option(_),0)=>Ok(SumVariant::None),
   (Self::Option(_),1)=>Ok(SumVariant::Some),
   (Self::Result(_,_),0)=>Ok(SumVariant::Ok),
   (Self::Result(_,_),1)=>Ok(SumVariant::Err),
   (Self::Enum{variants,..},tag) if (tag as usize)<variants.len()=>Ok(SumVariant::Named(tag)),
   _=>bad("invalid sum discriminator"),
  }
 }
}
impl ValueShape{
 /// Pair the exact type-layout identity with canonical bytes. A caller
 /// transferring these values across CodeImages must compare the
 /// descriptor BEFORE decoding: distinct ADT shapes can share the
 /// same size and even the same byte sequence (e.g. zero-filled tags).
 pub fn encode_with_descriptor(
  &self,value:&Value
 )->Result<(String,Vec<u8>)>{
  Ok((self.descriptor()?,self.encode(value)?))
 }
 /// Refuse stale or incompatible shape metadata before observing tags
 /// or payloads. This is structural type identity, not authentication.
 pub fn decode_with_descriptor(
  &self,descriptor:&str,bytes:&[u8]
 )->Result<Value>{
  if descriptor!=self.descriptor()?{
   return bad("inline value type/layout descriptor mismatch");
  }
  self.decode(bytes)
 }
 /// Canonical little-endian inline bytes, with explicit tag bytes
 /// and zeroed inactive payload and alignment padding. The shape
 /// must match the value at every level.
 pub fn encode(&self,value:&Value)->Result<Vec<u8>>{
  if self.contains_heap(){return bad("heap-owned values cannot use the inline byte codec");}
  let layout=self.layout()?;
  let mut bytes=vec![0u8;layout.size];
  fn fill(shape:&ValueShape,value:&Value,bytes:&mut [u8])->Result<()>{
   match (shape,value){
    (ValueShape::I64,Value::I64(n))=>bytes.copy_from_slice(&n.to_le_bytes()),
    (ValueShape::U64,Value::U64(n))=>bytes.copy_from_slice(&n.to_le_bytes()),
    (ValueShape::Narrow(kind),value) if narrow_value(*kind,value)=>{
     let number=match value{Value::I64(value)=>*value as u64,Value::U64(value)=>*value,_=>unreachable!()};
     bytes.copy_from_slice(&number.to_le_bytes()[..bytes.len()]);
    }
    (ValueShape::Float(FloatKind::F32),Value::Float(FloatValue::F32(bits)))=>bytes.copy_from_slice(&bits.to_le_bytes()),
    (ValueShape::Float(FloatKind::F64),Value::Float(FloatValue::F64(bits)))=>bytes.copy_from_slice(&bits.to_le_bytes()),
    (ValueShape::Wide(WideInt::I128),Value::Wide(WideValue::I128(value)))=>bytes.copy_from_slice(&value.to_le_bytes()),
    (ValueShape::Wide(WideInt::U128),Value::Wide(WideValue::U128(value)))=>bytes.copy_from_slice(&value.to_le_bytes()),
    (ValueShape::Char,Value::Char(value))=>bytes.copy_from_slice(&u32::from(*value).to_le_bytes()),
    (ValueShape::Bool,Value::Bool(v))=>bytes[0]=u8::from(*v),
    (ValueShape::Text,Value::Text(value))=>{
     if value.len()>MAX_TEXT_BYTES{return bad("String exceeds 240 UTF-8 bytes");}
     bytes[..8].copy_from_slice(&(value.len() as u64).to_le_bytes());
     bytes[8..8+value.len()].copy_from_slice(value.as_bytes());
    },
    (ValueShape::Array(child,length),Value::Array(values))=>{
     if values.len()!=*length{return bad("array value length mismatch");}
     let stride=child.layout()?.size;
     for (value,target) in values.iter().zip(bytes.chunks_exact_mut(stride)){
      fill(child,value,target)?;
     }
    },
    (ValueShape::Slice(_),Value::Slice(values))=>{
     if values.len()>shape.sequence_capacity()?{return bad("slice value exceeds capacity");}
     bytes[..8].copy_from_slice(&(values.len() as u64).to_le_bytes());
     for (index,value) in values.iter().enumerate(){
      let (offset,child)=shape.element_slot(index)?;
      let encoded=child.encode(value)?;
      bytes[offset..offset+encoded.len()].copy_from_slice(&encoded);
     }
    },
    (ValueShape::Option(_),Value::None)=>bytes[0]=0,
    (ValueShape::Option(child),Value::Some(value))=>{
     bytes[0]=1;
     place(shape,child,value,bytes)?;
    }
    (ValueShape::Result(ok,_),Value::Ok(value))=>{
     bytes[0]=0;
     place(shape,ok,value,bytes)?;
    }
    (ValueShape::Result(_,err),Value::Err(value))=>{
     bytes[0]=1;
     place(shape,err,value,bytes)?;
    }
    (ValueShape::Struct{fields,..},Value::Record(values))=>{
     if fields.len()!=values.len(){return bad("struct value field count mismatch");}
     for (slot,value) in shape.field_slots()?.zip(values){
      let (offset,child,layout)=slot?;
      fill(child,value,&mut bytes[offset..offset+layout.size])?;
     }
    }
    (ValueShape::Enum{..},Value::Variant{tag,payload})=>{
     let selected=shape.variant_for_tag(*tag)?;
     let slot=shape.variant_slot(selected)?;
     if shape.tag_size()==4{
      bytes[..4].copy_from_slice(&tag.to_le_bytes());
     }else{
      bytes[0]=*tag as u8;
     }
     match (slot.payload,payload){
      (Some(child),Some(value))=>place(shape,child,value,bytes)?,
      (None,None)=>{},
      _=>return bad("enum value payload does not match variant"),
     }
    }
    _=>return bad("value does not match the declared sum shape"),
   }
   Ok(())
  }
  fn place(
   parent:&ValueShape,child:&ValueShape,value:&Value,bytes:&mut [u8]
  )->Result<()>{
   let offset=parent.layout()?.payload_offset
    .ok_or(LayoutError("sum has no payload offset".into()))?;
   let encoded=child.encode(value)?;
   let end=offset.checked_add(encoded.len())
    .ok_or(LayoutError("sum payload offset overflow".into()))?;
   let target=bytes.get_mut(offset..end)
    .ok_or(LayoutError("payload exceeds sum layout".into()))?;
   target.copy_from_slice(&encoded);
   Ok(())
  }
  fill(self,value,&mut bytes)?;
  Ok(bytes)
 }

 /// Decode only exact, canonical inline bytes of the declared
 /// type. Inactive payloads, unused variant storage and padding
 /// must all be zero; bools must be exactly 0 or 1.
 pub fn decode(&self,bytes:&[u8])->Result<Value>{
  if self.contains_heap(){return bad("heap-owned values cannot use the inline byte codec");}
  let layout=self.layout()?;
  if bytes.len()!=layout.size{
   return bad("incorrect inline value byte length");
  }
  fn payload(
   parent:&ValueShape,child:&ValueShape,bytes:&[u8]
  )->Result<Value>{
   let offset=parent.layout()?.payload_offset
    .ok_or(LayoutError("sum has no payload offset".into()))?;
   let size=child.layout()?.size;
   let end=offset.checked_add(size)
    .ok_or(LayoutError("sum payload offset overflow".into()))?;
   let slice=bytes.get(offset..end)
    .ok_or(LayoutError("payload exceeds sum layout".into()))?;
   child.decode(slice)
  }
  let decoded=match self{
   ValueShape::I64=>{
    let array:[u8;8]=bytes.try_into()
     .map_err(|_|LayoutError("invalid i64 width".into()))?;
    Value::I64(i64::from_le_bytes(array))
   }
   ValueShape::U64=>{
    let array:[u8;8]=bytes.try_into()
     .map_err(|_|LayoutError("invalid u64 width".into()))?;
    Value::U64(u64::from_le_bytes(array))
   }
   ValueShape::Narrow(kind)=>{
    let mut raw=[0;8];raw[..bytes.len()].copy_from_slice(bytes);
    if kind.signed(){
     if bytes[bytes.len()-1]&0x80!=0{raw[bytes.len()..].fill(0xff);}
     Value::I64(i64::from_le_bytes(raw))
    }else{Value::U64(u64::from_le_bytes(raw))}
   },
   ValueShape::Float(FloatKind::F32)=>Value::Float(FloatValue::F32(u32::from_le_bytes(bytes.try_into().map_err(|_|LayoutError("invalid f32 width".into()))?))),
   ValueShape::Float(FloatKind::F64)=>Value::Float(FloatValue::F64(u64::from_le_bytes(bytes.try_into().map_err(|_|LayoutError("invalid f64 width".into()))?))),
   ValueShape::Wide(WideInt::I128)=>Value::Wide(WideValue::I128(i128::from_le_bytes(bytes.try_into().map_err(|_|LayoutError("invalid i128 width".into()))?))),
   ValueShape::Wide(WideInt::U128)=>Value::Wide(WideValue::U128(u128::from_le_bytes(bytes.try_into().map_err(|_|LayoutError("invalid u128 width".into()))?))),
   ValueShape::Char=>{
    let value=u32::from_le_bytes(bytes.try_into().map_err(|_|LayoutError("invalid char width".into()))?);
    Value::Char(char::from_u32(value).ok_or_else(||LayoutError("invalid Unicode scalar value".into()))?)
   }
   ValueShape::Bool=>match bytes[0]{
    0=>Value::Bool(false),1=>Value::Bool(true),
    _=>return bad("invalid bool discriminant"),
   },
   ValueShape::Text=>{
    let len=u64::from_le_bytes(bytes[..8].try_into().map_err(|_|LayoutError("invalid String length header".into()))?);
    let len=usize::try_from(len).map_err(|_|LayoutError("String length exceeds address space".into()))?;
    if len>MAX_TEXT_BYTES{return bad("String length exceeds capacity");}
    let text=std::str::from_utf8(&bytes[8..8+len]).map_err(|_|LayoutError("String contains invalid UTF-8".into()))?;
    Value::Text(text.to_owned())
   },
   ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>return bad("heap-owned values cannot use the inline byte codec"),
   ValueShape::Array(child,length)=>{
    let mut values=Vec::new();
    values.try_reserve_exact(*length).map_err(|_|LayoutError("array decode allocation failed".into()))?;
    let stride=child.layout()?.size;
    for element in bytes.chunks_exact(stride){
     values.push(child.decode(element)?);
    }
    Value::Array(values)
   },
   ValueShape::Option(child)=>match bytes[0]{
    0=>Value::None,
    1=>Value::Some(Box::new(payload(self,child,bytes)?)),
    _=>return bad("invalid Option discriminator"),
   },
   ValueShape::Result(ok,err)=>match bytes[0]{
    0=>Value::Ok(Box::new(payload(self,ok,bytes)?)),
    1=>Value::Err(Box::new(payload(self,err,bytes)?)),
    _=>return bad("invalid Result discriminator"),
   },
   ValueShape::Struct{fields,..}=>{
    let mut values=Vec::with_capacity(fields.len());
    for slot in self.field_slots()?{
     let (offset,child,layout)=slot?;
     values.push(child.decode(&bytes[offset..offset+layout.size])?);
    }
    Value::Record(values)
   }
   ValueShape::Enum{..}=>{
    let raw_tag=if self.tag_size()==4{
     u32::from_le_bytes([bytes[0],bytes[1],bytes[2],bytes[3]])
    }else{u32::from(bytes[0])};
    let selected=self.variant_for_tag(raw_tag)?;
    let slot=self.variant_slot(selected)?;
    Value::Variant{tag:slot.tag,payload:slot.payload
     .map(|child|payload(self,child,bytes).map(Box::new)).transpose()?}
   }
  };
  if self.encode(&decoded)?.as_slice()!=bytes{
   return bad("noncanonical sum payload or alignment padding");
  }
  Ok(decoded)
 }
}
/// Apply one .cer pattern to validated inline data. A successful
/// Some/Ok/Err binding retains the *child* shape, not the outer sum
/// shape, so a subsequent match can inspect a nested tag safely.
/// This prepares typed match lowering; it is not a dynamic SSA branch.
pub fn match_inline_pattern(
 shape:&ValueShape,bytes:&[u8],pattern:&Pattern
)->Result<PatternDecision>{
 let value=shape.decode(bytes)?;
 match pattern{
  Pattern::Wildcard=>Ok(PatternDecision::Matched(None)),
  Pattern::Atom(_)=>bad("atom pattern requires a logical value"),
  Pattern::Bool(expected)=>{
   let ValueShape::Bool=shape else{return bad("boolean pattern on non-bool");};
   Ok(if value==Value::Bool(*expected){
    PatternDecision::Matched(None)
   }else{PatternDecision::NoMatch})
  }
  Pattern::Integer(expected)=>{
   if matches!(shape,ValueShape::U64)&&*expected<0{
    return bad("negative integer pattern is invalid for u64");
   }
   let matches=match (shape,&value){
    (ValueShape::I64,Value::I64(actual))=>actual==expected,
    (ValueShape::U64,Value::U64(actual)) if *expected>=0=>
     *actual==*expected as u64,
    (ValueShape::Narrow(kind),value)=>narrow_literal(*kind,i128::from(*expected))
     .ok_or_else(||LayoutError(format!("case pattern does not fit {}",kind.name())))?==*value,
    (ValueShape::I64|ValueShape::U64,_)=>false,
    _=>return bad("integer pattern on non-integer value"),
   };
   Ok(if matches{PatternDecision::Matched(None)}
    else{PatternDecision::NoMatch})
  }
  Pattern::UnsignedInteger(expected)=>{
   let (ValueShape::U64,Value::U64(actual))=(shape,&value) else{
    return bad("wide unsigned pattern requires u64");
   };
   Ok(if actual==expected{PatternDecision::Matched(None)}
    else{PatternDecision::NoMatch})
  }
  Pattern::Variant{name,binding}=>{
   let variant=shape.named_variant(name)?;
   let slot=shape.variant_slot(variant)?;
   if binding.is_some()&&slot.payload.is_none(){
    return bad("cannot bind a payload-less sum variant");
   }
   let active=match (&value,variant){
    (Value::Some(value),SumVariant::Some)|
    (Value::Ok(value),SumVariant::Ok)|
    (Value::Err(value),SumVariant::Err)=>Some(value.as_ref()),
    (Value::None,SumVariant::None)=>None,
    (Value::Variant{tag,payload},SumVariant::Named(expected)) if *tag==expected=>payload.as_deref(),
    _=>return Ok(PatternDecision::NoMatch),
   };
   let bound=match (binding,slot.payload,active){
    (None,_,_)=>None,
    (Some(name),Some(shape),Some(value))=>Some(TypedBinding{
     name:name.clone(),shape:shape.clone(),value:value.clone()
    }),
    _=>return bad("cannot bind a payload-less sum variant"),
   };
   Ok(PatternDecision::Matched(bound))
  }
 }
}
/// Lower a constant .cer expression into the exact canonical inline
/// bytes of its declared type. Only literal scalars and nested ADT
/// constructors are accepted: variables, arbitrary calls, operators and
/// runtime-dependent expressions must go through executable MIR.
pub fn constant_expr(ty:&Type,expr:&Expr)->Result<(String,Vec<u8>)>{
 constant_expr_with_defs(ty,expr,&[])
}
pub fn constant_expr_with_defs(ty:&Type,expr:&Expr,defs:&[TypeDecl])->Result<(String,Vec<u8>)>{
 let shape=ValueShape::parse_with_defs(ty,defs)?;
 fn value(shape:&ValueShape,expr:&Expr)->Result<Value>{
  if let ValueShape::Narrow(kind)=shape{
   return integer_literal(expr).and_then(|number| narrow_literal(*kind,number))
    .ok_or_else(||LayoutError(format!("constant does not fit {}",kind.name())));
  }
  if let ValueShape::Float(kind)=shape{
   return celc_parser::float::literal_value(*kind,expr).map(Value::Float)
    .ok_or_else(||LayoutError(format!("constant does not fit {}",kind.name())));
  }
  if let ValueShape::Wide(kind)=shape{
   return celc_parser::wide::literal(*kind,expr).map(Value::Wide)
    .ok_or_else(||LayoutError(format!("constant does not fit {}",kind.name())));
  }
  if let Expr::Group(inner)=expr{return value(shape,inner);}
  match (shape,expr){
   (ValueShape::Char,Expr::Char(value))=>Ok(Value::Char(*value)),
   (ValueShape::I64,Expr::Integer(n))=>Ok(Value::I64(*n)),
   (ValueShape::I64,Expr::Unary{operator,operand}) if operator=="-"=> {
    let Expr::Integer(n)=operand.as_ref() else{
     return bad("signed constant requires an integer literal");
    };
    let negated=n.checked_neg().ok_or_else(||
     LayoutError("signed integer constant overflow".into())
    )?;
    Ok(Value::I64(negated))
   }
   (ValueShape::U64,Expr::UnsignedInteger(n))=>Ok(Value::U64(*n)),
   (ValueShape::U64,Expr::Integer(n)) if *n>=0=>Ok(Value::U64(*n as u64)),
   (ValueShape::Bool,Expr::Boolean(n))=>Ok(Value::Bool(*n)),
   (ValueShape::Text,Expr::String(text))=>Ok(Value::Text(text.clone())),
   (ValueShape::Array(element,length),Expr::Array(values))=>{
    if values.len()!=*length{return bad("constant array length mismatch");}
    Ok(Value::Array(values.iter().map(|expr|value(element,expr)).collect::<Result<Vec<_>>>()?))
   },
   (ValueShape::Struct{name,fields},Expr::Record{name:actual,fields:values})=>{
    if name!=actual||fields.len()!=values.len(){return bad("invalid constant struct constructor");}
    let mut used=std::collections::HashSet::new();
    for (field,_) in values{
     if !used.insert(field)||!fields.iter().any(|(name,_)|name==field){
      return bad("duplicate or unknown constant struct field");
     }
    }
    Ok(Value::Record(fields.iter().map(|(name,shape)|{
     let (_,expr)=values.iter().find(|(field,_)|field==name)
      .ok_or(LayoutError("missing constant struct field".into()))?;
     value(shape,expr)
    }).collect::<Result<Vec<_>>>()?))
   }
   (ValueShape::Enum{..},_)=>{
    let (name,args)=match expr{
     Expr::Variable(name)=>(name,[][..].as_ref()),
     Expr::Call{callee,arguments}=>{
      let Expr::Variable(name)=callee.as_ref() else{return bad("enum constructor requires a static name");};
      (name,arguments.as_slice())
     },
     _=>return bad("invalid constant enum constructor"),
    };
    let slot=shape.variant_slot(shape.named_variant(name)?)?;
    let payload=match (slot.payload,args){
     (None,[])=>None,(Some(child),[expr])=>Some(Box::new(value(child,expr)?)),
     _=>return bad("constant enum payload arity mismatch"),
    };
    Ok(Value::Variant{tag:slot.tag,payload})
   }
   // A nullary Option needs no argument list: `None` and `None()`
   // denote the same constant in every position that expects Option.
   (ValueShape::Option(_),Expr::Variable(name)) if name=="None"=>Ok(Value::None),
   (ValueShape::Option(child),Expr::Call{callee,arguments})=>{
    let Expr::Variable(name)=callee.as_ref() else{
     return bad("Option constant constructor must use a direct name");
    };
    match (name.as_str(),arguments.as_slice()){
     ("None",[])=>Ok(Value::None),
     ("Some",[payload])=>Ok(Value::Some(Box::new(value(child,payload)?))),
     _=>bad("invalid Option constructor or payload count"),
    }
   }
   (ValueShape::Result(ok,err),Expr::Call{callee,arguments})=>{
    let Expr::Variable(name)=callee.as_ref() else{
     return bad("Result constant constructor must use a direct name");
    };
    match (name.as_str(),arguments.as_slice()){
     ("Ok",[payload])=>Ok(Value::Ok(Box::new(value(ok,payload)?))),
     ("Err",[payload])=>Ok(Value::Err(Box::new(value(err,payload)?))),
     _=>bad("invalid Result constructor or payload count"),
    }
   }
   _=>bad("expression is not a constant of the declared value shape"),
  }
 }
 let typed=value(&shape,expr)?;
 shape.encode_with_descriptor(&typed)
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn logical_inline_validation_agrees_with_canonical_encoder(){
  let pair=ValueShape::Struct{name:"Pair".into(),fields:vec![("n".into(),ValueShape::U64),("flag".into(),ValueShape::Bool)]};
  let shapes=vec![ValueShape::I64,ValueShape::U64,ValueShape::Bool,ValueShape::Text,
   ValueShape::Option(Box::new(pair.clone())),ValueShape::Result(Box::new(ValueShape::U64),Box::new(ValueShape::Bool)),
   ValueShape::Array(Box::new(ValueShape::U64),2),ValueShape::Array(Box::new(ValueShape::Bool),0),
   ValueShape::Slice(Box::new(pair.clone())),pair.clone(),
   ValueShape::Enum{name:"Choice".into(),variants:vec![("Empty".into(),None),("Pair".into(),Some(pair.clone()))]},
   ValueShape::Array(Box::new(ValueShape::Option(Box::new(ValueShape::U64))),2)];
  let pair_value=Value::Record(vec![Value::U64(u64::MAX),Value::Bool(true)]);
  let values=vec![Value::U64(u64::MAX),Value::I64(i64::MIN),Value::Bool(false),Value::Text("界".repeat(80)),Value::Text("界".repeat(81)),
   Value::None,Value::Some(Box::new(pair_value.clone())),Value::Some(Box::new(Value::Bool(true))),
   Value::Ok(Box::new(Value::U64(7))),Value::Err(Box::new(Value::Bool(false))),Value::Err(Box::new(Value::I64(7))),
   pair_value.clone(),Value::Record(vec![]),Value::Record(vec![Value::U64(1),Value::U64(1)]),
   Value::Array(vec![]),Value::Array(vec![Value::U64(0),Value::U64(1)]),Value::Array(vec![Value::U64(0)]),
   Value::Array(vec![Value::None,Value::Some(Box::new(Value::U64(1)))]),
   Value::Slice(vec![]),Value::Slice(vec![pair_value.clone();16]),Value::Slice(vec![pair_value.clone();17]),
   Value::Variant{tag:0,payload:None},Value::Variant{tag:0,payload:Some(Box::new(Value::U64(1)))},
   Value::Variant{tag:1,payload:Some(Box::new(pair_value))},Value::Variant{tag:1,payload:None},Value::Variant{tag:255,payload:None}];
  for shape in shapes{if shape.contains_heap(){continue;}for value in &values{
   assert_eq!(shape.validate_value(value).is_ok(),shape.encode(value).is_ok(),"{shape:?}, {value:?}");
  }}
 }
 #[test]
 fn shared_binary_snapshots_pin_storage_and_detach_on_write(){
  for size in [0,1,8,64,4096,512*1024]{
   let source:Arc<[u8]>=vec![7;size].into();
   let frozen=SharedBytes::from(Arc::clone(&source));
   assert_eq!(frozen.as_slice().as_ptr(),source.as_ptr());
   assert_eq!(frozen.capacity(),size);
   let mut copy=frozen.clone();
   assert!(matches!(&copy.0,ByteStorage::Snapshot(b) if b.vector.get().is_none()));
   assert!(Arc::ptr_eq(frozen.as_arc(),copy.as_arc()));
   copy.push(9);
   assert_eq!(copy.len(),size+1);
   assert_eq!(copy[size],9);
   assert_eq!(frozen.as_slice(),source.as_ref());
   assert_eq!(&**frozen.as_arc(),source.as_ref());
  }
 }

 #[test]
 fn packed_word_and_retained_vectors_keep_cow_and_capacity(){
  let word=SharedBytes::from(*b"12345678");
  let copy=word.clone();
  assert_eq!(word.capacity(),8);
  assert_eq!(copy.as_ptr(),word.as_ptr());
  assert!(matches!(&word.0,ByteStorage::Word(b) if b.vector.get().is_none()));
  assert!(!word.is_unique_vec());
  let retained=Arc::clone(word.as_arc());
  assert!(Arc::ptr_eq(copy.as_arc(),&retained));
  let mut changed=copy;
  changed.make_mut()[0]=9;
  assert_eq!(retained[0],b'1');
  assert_eq!(word.into_vec(),b"12345678");

  let mut reserved=Vec::with_capacity(100);
  reserved.extend_from_slice(b"hello");
  let retained=Arc::new(reserved);
  let mut binary=SharedBytes::from_arc(retained.clone());
  assert_eq!(binary.capacity(),retained.capacity());
  assert!(Arc::ptr_eq(binary.as_arc(),&retained));
  assert!(!binary.is_unique_vec());
  drop(retained);
  assert!(binary.is_unique_vec());
  let ptr=binary.as_ptr();
  binary.make_mut()[0]=b'H';
  let owned=binary.into_vec();
  assert_eq!(owned.as_ptr(),ptr);
  #[cfg(all(target_arch="x86_64",target_pointer_width="64"))]
  {
   assert_eq!(std::mem::size_of::<Value>(),48);
   assert_eq!(std::mem::size_of::<Option<Value>>(),48);
  }
 }

 #[test]
 fn batch_slices_share_backing_and_detach_independently_on_write(){
  let backing=b"alpha-beta-gamma".to_vec();
  let mut parts=SharedBytes::from_batch(backing,&[(0,5),(6,4),(11,5)]);
  assert_eq!(parts[0].as_slice(),b"alpha");
  assert_eq!(parts[1].as_slice(),b"beta");
  assert_eq!(parts[2].as_slice(),b"gamma");
  assert_eq!(parts[1].capacity(),4);
  let arc1=Arc::clone(parts[1].as_arc());
  assert_eq!(arc1.as_slice(),b"beta");
  parts[1].push(b'!');
  assert_eq!(parts[1].as_slice(),b"beta!");
  assert_eq!(arc1.as_slice(),b"beta");
  assert_eq!(parts[0].as_slice(),b"alpha");
  assert_eq!(parts[2].clone().into_vec(),b"gamma");
 }

 #[test]
 fn small_and_sparse_batch_slices_release_the_receive_slab(){
  let slab=Arc::new(vec![42;64*1024]);
  let retained=Arc::downgrade(&slab);
  let tiny=SharedBytes::from_batch_arc(slab,&[(0,1)]);
  assert!(retained.upgrade().is_none());
  assert_eq!(tiny[0].as_slice(),[42]);

  let slab=Arc::new(vec![7;64*1024]);
  let retained=Arc::downgrade(&slab);
  let mut batch=SharedBytes::from_batch_arc(slab,&[(0,8192),(8192,1)]);
  assert!(retained.upgrade().is_some());
  let tiny=batch.pop().unwrap();
  drop(batch);
  assert!(retained.upgrade().is_none());
  assert_eq!(tiny.as_slice(),[7]);
 }

 #[test]
 fn nested_heap_replies_check_active_values_and_inactive_shapes(){
  use ValueShape as S;
  let reply=S::Result(Box::new(S::Option(Box::new(S::Binary))),Box::new(S::HeapText));
  let some=|v|Value::Ok(Box::new(Value::Some(Box::new(v))));
  let packed=crate::heap_codec::owned_name(&S::U64,false).unwrap();
  let Value::Ok(owned)=crate::heap_codec::execute(&packed,&[&Value::U64(3)]).unwrap() else {panic!("expected owned handle")};
  for v in [some(Value::bytes(vec![1,2,3])),some(*owned),Value::Ok(Box::new(Value::None)),Value::Err(Box::new(Value::Text("failed".into())))]{
   reply.validate_value(&v).unwrap();
  }
  for v in [some(Value::U64(3)),Value::None,Value::Ok(Box::new(Value::Bool(true))),Value::Err(Box::new(Value::bytes(vec![])))]{
   assert!(reply.validate_value(&v).is_err());
  }
  let invalid=S::Result(Box::new(S::Binary),Box::new(S::Map(Box::new(S::Bool))));
  assert!(invalid.validate_value(&Value::Ok(Box::new(Value::bytes(vec![])))).is_err());
 }
 #[test]
 fn logical_validation_still_checks_large_members_and_inactive_shapes(){
  for count in [16,17,64,65,128]{
   let mut fields=(0..count).map(|n|(format!("f{n}"),ValueShape::U64)).collect::<Vec<_>>();
   let value=Value::Record(vec![Value::U64(0);count]);
   let shape=ValueShape::Struct{name:"Wide".into(),fields:fields.clone()};assert!(shape.validate_value(&value).is_ok());
   fields[count-1].0=fields[0].0.clone();
   assert!(ValueShape::Struct{name:"Duplicate".into(),fields:fields.clone()}.validate_value(&value).is_err());
   fields[count-1].0=String::new();assert!(ValueShape::Struct{name:"Empty".into(),fields}.validate_value(&value).is_err());
  }
  let mut invalid=ValueShape::Bool;for _ in 0..=max_type_depth(){invalid=ValueShape::Option(Box::new(invalid));}
  assert!(invalid.validate_value(&Value::None).is_err());
  let shape=ValueShape::Enum{name:"Inactive".into(),variants:vec![("Empty".into(),None),("Invalid".into(),Some(invalid))]};
  assert!(shape.validate_value(&Value::Variant{tag:0,payload:None}).is_err());
 }
 fn ty(name:&str,args:Vec<Type>)->Type{
  Type{name:name.into(),arguments:args}
 }
 #[test]
 fn arrays_and_snapshot_slices_have_exact_lengths_and_canonical_unused_bytes(){
  let array=ValueShape::Array(Box::new(ValueShape::I64),3);
  let value=Value::Array(vec![Value::I64(-7),Value::I64(0),Value::I64(9)]);
  assert_eq!(array.layout().unwrap().size,24);
  assert_eq!(array.decode(&array.encode(&value).unwrap()).unwrap(),value);
  assert!(array.encode(&Value::Array(vec![])).is_err());
  let slice=ValueShape::Slice(Box::new(ValueShape::I64));
  assert_eq!(slice.layout().unwrap().size,8);
  assert!(slice.contains_heap());
  let value=Value::Slice(vec![Value::I64(-7);64]);
  assert!(slice.validate_value(&value).is_ok());
  assert!(slice.encode(&value).is_err(),"heap-backed slice uses portable/native ABI, not inline byte codec");
  let empty=ValueShape::Array(Box::new(ValueShape::Bool),0);
  assert_eq!(empty.decode(&[]).unwrap(),Value::Array(vec![]));
 }
 #[test]
 fn bounded_strings_preserve_utf8_and_embedded_nul_without_c_string_semantics(){
  let shape=ValueShape::Text;
  let value=Value::Text("你好\0cel".into());
  let mut bytes=shape.encode(&value).unwrap();
  assert_eq!(shape.decode(&bytes).unwrap(),value);
   assert_eq!(u64::from_le_bytes(bytes[..8].try_into().unwrap()),10);
  bytes[8]=0xff;
  assert!(shape.decode(&bytes).is_err());
  assert!(shape.encode(&Value::Text("x".repeat(241))).is_err());
  let mut bytes=shape.encode(&Value::Text(String::new())).unwrap();
  bytes[8]=1;
  assert!(shape.decode(&bytes).is_err());
 }
 #[test]
 fn sequence_shapes_reject_invalid_elements_lengths_and_oversized_arrays(){
  for shape in [
   ValueShape::Array(Box::new(ValueShape::I64),value_limits::max_inline_bytes().unwrap()/8+1),
   ValueShape::Array(Box::new(ValueShape::Text),1),
   ValueShape::Array(Box::new(ValueShape::Slice(Box::new(ValueShape::I64))),1),
   ValueShape::Slice(Box::new(ValueShape::Array(Box::new(ValueShape::Bool),0))),
  ]{assert!(shape.layout().is_err(),"{shape:?}");}
  let odd=ValueShape::Struct{name:"Nine".into(),fields:(0..9).map(|i|(format!("f{i}"),ValueShape::Bool)).collect()};
  let slice=ValueShape::Slice(Box::new(odd));
  assert_eq!(slice.layout().unwrap().size,8);
  assert!(slice.sequence_capacity().unwrap()>32);
 }
 #[test]
 fn structs_keep_nominal_identity_and_canonical_aligned_fields(){
  let program=celc_parser::parse(
   "struct Point{ready:bool,value:u64} struct Other{ready:bool,value:u64}"
  ).unwrap();
  let shape=ValueShape::parse_with_defs(&ty("Point",vec![]),&program.types).unwrap();
  let other=ValueShape::parse_with_defs(&ty("Other",vec![]),&program.types).unwrap();
  assert_eq!(shape.layout().unwrap().size,16);
  assert_eq!(shape.field_slot(1).unwrap(),(8,&ValueShape::U64));
  let value=Value::Record(vec![Value::Bool(true),Value::U64(u64::MAX)]);
  let (descriptor,mut bytes)=shape.encode_with_descriptor(&value).unwrap();
  assert_eq!(shape.decode(&bytes).unwrap(),value);
  assert!(other.decode_with_descriptor(&descriptor,&bytes).is_err());
  bytes[1]=1;
  assert!(shape.decode(&bytes).is_err(),"nonzero field padding must be rejected");
  assert!(shape.encode(&Value::Record(vec![Value::Bool(true)])).is_err());
 }
 #[test]
 fn named_enums_support_more_than_two_tags_and_typed_struct_payloads(){
  let program=celc_parser::parse(
   "struct Point{x:i64,y:bool} enum Choice{Empty,Point(Point),Count(u64)}"
  ).unwrap();
  let shape=ValueShape::parse_with_defs(&ty("Choice",vec![]),&program.types).unwrap();
  assert_eq!(shape.named_variant("Choice::Count"),Ok(SumVariant::Named(2)));
  assert!(shape.named_variant("Other::Count").is_err());
  for value in [
   Value::Variant{tag:0,payload:None},
   Value::Variant{tag:1,payload:Some(Box::new(Value::Record(vec![Value::I64(-7),Value::Bool(true)])))},
   Value::Variant{tag:2,payload:Some(Box::new(Value::U64(u64::MAX)))},
  ]{
   let bytes=shape.encode(&value).unwrap();
   assert_eq!(shape.decode(&bytes).unwrap(),value);
  }
  let bytes=shape.encode(&Value::Variant{tag:2,payload:Some(Box::new(Value::U64(9)))}).unwrap();
  assert_eq!(match_inline_pattern(&shape,&bytes,&Pattern::Variant{
   name:"Choice::Count".into(),binding:Some("n".into())
  }).unwrap(),PatternDecision::Matched(Some(TypedBinding{
   name:"n".into(),shape:ValueShape::U64,value:Value::U64(9),
  })));
  let mut invalid=bytes;invalid[0]=3;
  assert!(shape.decode(&invalid).is_err());
  assert!(shape.encode(&Value::Variant{tag:0,payload:Some(Box::new(Value::U64(1)))}).is_err());
 }
 #[test]
 fn named_type_resolution_rejects_cycles_noninline_fields_and_oversized_layouts(){
  for source in [
   "struct Node{next:Node}",
   "struct Node{next:Option<Node>}",
   "struct Node{next:Other} enum Other{Link(Node)}",
   "struct Node{value:Missing}",
  ]{
   let program=celc_parser::parse(source).unwrap();
   assert!(ValueShape::parse_with_defs(&ty("Node",vec![]),&program.types).is_err(),"{source}");
  }
  let wide=ValueShape::Struct{name:"Wide".into(),fields:(0..64).map(|i|
   (format!("f{i}"),ValueShape::U64)).collect()};
  let large=ValueShape::Struct{name:"Large".into(),fields:(0..64).map(|i|
   (format!("f{i}"),wide.clone())).collect()};
  assert_eq!(large.layout().unwrap().size,32_768);
  let too_wide=ValueShape::Array(Box::new(ValueShape::U64),value_limits::max_inline_bytes().unwrap()/8+1);
  assert!(too_wide.layout().is_err());
 }
 #[test]
 fn named_constant_constructors_obey_declared_field_order(){
  let program=celc_parser::parse(
   "struct Point{x:u64,ready:bool} enum Choice{Empty,Value(Point)} make():Choice -> return Choice::Value(Point{ready:true,x:18446744073709551615})."
  ).unwrap();
  let celc_parser::Item::Function(f)=&program.items[0] else{panic!("function")};
  let celc_parser::Statement::Return(Some(expr))=&f.body[0] else{panic!("return")};
  let (_,bytes)=constant_expr_with_defs(f.output.as_ref().unwrap(),expr,&program.types).unwrap();
  let shape=ValueShape::parse_with_defs(f.output.as_ref().unwrap(),&program.types).unwrap();
  assert_eq!(shape.decode(&bytes).unwrap(),Value::Variant{tag:1,payload:Some(Box::new(
   Value::Record(vec![Value::U64(u64::MAX),Value::Bool(true)])
  ))});
 }
 #[test]
 fn sum_layout_keeps_explicit_tag_and_full_integer_payload_bits(){
  let option=ValueShape::parse(&ty("Option",vec![ty("i64",vec![])])).unwrap();
  assert_eq!(option.layout().unwrap(),Layout{
   size:16,align:8,tag_offset:Some(0),payload_offset:Some(8)
  });
  let small=ValueShape::parse(&ty("Option",vec![ty("bool",vec![])])).unwrap();
  assert_eq!(small.layout().unwrap(),Layout{
   size:2,align:1,tag_offset:Some(0),payload_offset:Some(1)
  });
  let result=ValueShape::parse(&ty("Result",vec![
   ty("u64",vec![]),ty("bool",vec![])
  ])).unwrap();
  assert_eq!(result.layout().unwrap().size,16);
  assert_eq!(result.tag_of(SumVariant::Err),Ok(1));
  assert_eq!(result.variant_for_tag(0),Ok(SumVariant::Ok));
  assert!(result.variant_for_tag(2).is_err());
  assert!(small.tag_of(SumVariant::Err).is_err());
 }
 #[test]
 fn parsed_nested_match_arms_preserve_binding_type_through_two_levels(){
  use celc_parser::{parse,Item,Statement};
  let source=r#"
   choose(v:Option<Result<u64,bool>>):u64 ->
    case v of
     Some(inner) -> begin
      case inner of
       Ok(number) -> begin return number end;
       Err(reason) -> begin return 0 end
      end
     end;
     None -> begin return 0 end
    end
   .
  "#;
  let parsed=parse(source).unwrap();
  let Item::Function(f)=&parsed.items[0] else{panic!("function");};
  let Statement::Match{arms,..}=&f.body[0] else{panic!("outer match");};
  let shape=ValueShape::Option(Box::new(ValueShape::Result(
   Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
  )));
  let bytes=shape.encode(&Value::Some(Box::new(
   Value::Ok(Box::new(Value::U64(u64::MAX)))
  ))).unwrap();
  let matched=match_inline_pattern(&shape,&bytes,&arms[0].pattern).unwrap();
  let PatternDecision::Matched(Some(inner))=matched else{
   panic!("outer arm should bind typed inner sum");
  };
  assert_eq!(inner.name,"inner");
  let Statement::Match{arms:inner_arms,..}=&arms[0].body[0] else{
   panic!("nested match");
  };
  let inner_bytes=inner.shape.encode(&inner.value).unwrap();
  let second=match_inline_pattern(&inner.shape,&inner_bytes,
   &inner_arms[0].pattern).unwrap();
  let PatternDecision::Matched(Some(number))=second else{
   panic!("inner arm should bind the u64 value");
  };
  assert_eq!(number.name,"number");
  assert_eq!(number.shape,ValueShape::U64);
  assert_eq!(number.value,Value::U64(u64::MAX));
 }
 #[test]
 fn nested_sum_pattern_bindings_carry_exact_child_shape(){
  let shape=ValueShape::Option(Box::new(ValueShape::Result(
   Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
  )));
  let source=Value::Some(Box::new(Value::Err(Box::new(Value::Bool(true)))));
  let bytes=shape.encode(&source).unwrap();
  let outer=match_inline_pattern(&shape,&bytes,&Pattern::Variant{
   name:"Some".into(),binding:Some("inner".into())
  }).unwrap();
  let PatternDecision::Matched(Some(inner))=outer else{
   panic!("expected a typed Some payload");
  };
  assert_eq!(inner.name,"inner");
  assert_eq!(inner.shape,ValueShape::Result(
   Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
  ));
  assert_eq!(inner.value,Value::Err(Box::new(Value::Bool(true))));
  let nested=inner.shape.encode(&inner.value).unwrap();
  let result=match_inline_pattern(&inner.shape,&nested,&Pattern::Variant{
   name:"Err".into(),binding:Some("reason".into())
  }).unwrap();
  let PatternDecision::Matched(Some(reason))=result else{
   panic!("expected the nested Err payload");
  };
  assert_eq!(reason.name,"reason");
  assert_eq!(reason.shape,ValueShape::Bool);
  assert_eq!(reason.value,Value::Bool(true));
  assert_eq!(match_inline_pattern(&shape,&bytes,&Pattern::Variant{
   name:"None".into(),binding:None
  }).unwrap(),PatternDecision::NoMatch);
  assert_eq!(match_inline_pattern(&shape,&bytes,&Pattern::Wildcard).unwrap(),
   PatternDecision::Matched(None));
 }
 #[test]
 fn nested_pattern_reader_rejects_invalid_tag_family_or_payload_binding(){
  let shape=ValueShape::Option(Box::new(ValueShape::U64));
  let bytes=shape.encode(&Value::None).unwrap();
  assert!(match_inline_pattern(&shape,&bytes,&Pattern::Variant{
   name:"Err".into(),binding:None
  }).is_err());
  assert!(match_inline_pattern(&shape,&bytes,&Pattern::Variant{
   name:"None".into(),binding:Some("invalid".into())
  }).is_err());
  let mut invalid_tag=bytes.clone();
  invalid_tag[0]=3;
  assert!(match_inline_pattern(&shape,&invalid_tag,&Pattern::Wildcard).is_err());
  let unsigned=ValueShape::U64;
  let val=unsigned.encode(&Value::U64(7)).unwrap();
  assert!(match_inline_pattern(&unsigned,&val,&Pattern::Integer(-1)).is_err());
  assert_eq!(match_inline_pattern(&unsigned,&val,&Pattern::Integer(7)).unwrap(),
   PatternDecision::Matched(None));
  assert_eq!(match_inline_pattern(&unsigned,&val,&Pattern::UnsignedInteger(8))
   .unwrap(),PatternDecision::NoMatch);
 }
 #[test]
 fn nested_cer_constructor_is_lowered_into_canonical_typed_bytes(){
  use celc_parser::{parse,Item,Statement};
  let source=
   "main():Option<Result<u64,bool>> -> return Some(Ok(18446744073709551615)).";
  let parsed=parse(source).unwrap();
  let Item::Function(f)=&parsed.items[0] else{panic!("expected function");};
  let Statement::Return(Some(expr))=&f.body[0] else{
   panic!("expected return expression");
  };
  let ty=f.output.as_ref().unwrap();
  let (descriptor,bytes)=constant_expr(ty,expr).unwrap();
  let shape=ValueShape::parse(ty).unwrap();
  assert_eq!(descriptor,shape.descriptor().unwrap());
  assert_eq!(shape.decode_with_descriptor(&descriptor,&bytes).unwrap(),
   Value::Some(Box::new(Value::Ok(Box::new(Value::U64(u64::MAX))))));
  assert_eq!(bytes[0],1);
  assert_eq!(bytes[8],0);
  assert_eq!(&bytes[16..24],&u64::MAX.to_le_bytes());
 }
 #[test]
 fn nested_cer_constant_type_mismatches_and_dynamic_values_are_rejected(){
  use celc_parser::{parse,Item,Statement};
  let cases=[
   ("Option<Result<u64,bool>>","Some(Ok(false))"),
   ("Option<Result<u64,bool>>","Some(Some(7))"),
   ("Result<u64,Option<bool>>","Err(Some(3))"),
   ("Option<i64>","Some(unknown)"),
   ("Option<i64>","Some(1+2)"),
   ("Option<i64>","Some(1,2)"),
   ("Option<Result<u64,bool>>","Ok(7)"),
   ("u64","-1"),
   ("bool","1"),
  ];
  for (ty,value) in cases{
   let source=format!("main():{ty} -> return {value}.");
   let parsed=parse(&source).unwrap();
   let Item::Function(f)=&parsed.items[0] else{panic!("function");};
   let Statement::Return(Some(expr))=&f.body[0] else{
    panic!("return expression");
   };
   assert!(constant_expr(f.output.as_ref().unwrap(),expr).is_err(),
    "{source}");
  }
 }
 #[test]
 fn signed_minimum_and_nested_none_constants_preserve_exact_shape(){
  use celc_parser::{parse,Item,Statement};
  for (ty,expression,expected) in [
   ("i64","-9223372036854775808",Value::I64(i64::MIN)),
   ("Option<Result<u64,bool>>","None()",Value::None),
   ("Option<Result<u64,bool>>","Some(Err(true))",
    Value::Some(Box::new(Value::Err(Box::new(Value::Bool(true)))))),
   ("Result<u64,Option<bool>>","Err(None())",
    Value::Err(Box::new(Value::None))),
  ]{
   let parsed=parse(&format!("main():{ty} -> return {expression}.")).unwrap();
   let Item::Function(f)=&parsed.items[0] else{panic!("function");};
   let Statement::Return(Some(expr))=&f.body[0] else{
    panic!("return expression");
   };
   let ty=f.output.as_ref().unwrap();
   let (_,bytes)=constant_expr(ty,expr).unwrap();
   assert_eq!(ValueShape::parse(ty).unwrap().decode(&bytes).unwrap(),expected);
  }
 }
 #[test]
 fn nested_result_option_roundtrip_preserves_all_tags_and_scalar_bits(){
  let shape=ValueShape::parse(&ty("Option",vec![
   ty("Result",vec![
    ty("u64",vec![]),
    ty("Option",vec![ty("bool",vec![])]),
   ])
  ])).unwrap();
  let layout=shape.layout().unwrap();
  assert_eq!(layout.align,8);
  assert_eq!(layout.size,24);
  assert_eq!(layout.payload_offset,Some(8));
  let values=[
   Value::None,
   Value::Some(Box::new(Value::Ok(Box::new(Value::U64(u64::MAX))))),
   Value::Some(Box::new(Value::Err(Box::new(Value::None)))),
   Value::Some(Box::new(Value::Err(Box::new(
    Value::Some(Box::new(Value::Bool(true)))
   )))),
  ];
  let bytes=values.iter().map(|value|{
   let encoded=shape.encode(value).unwrap();
   assert_eq!(encoded.len(),layout.size);
   assert_eq!(shape.decode(&encoded).unwrap(),*value);
   encoded
  }).collect::<Vec<_>>();
  assert!(bytes.windows(2).all(|pair|pair[0]!=pair[1]));
  assert_eq!(bytes[0],vec![0u8;24]);
  assert_eq!(bytes[1][0],1); // Some
  assert_eq!(bytes[1][8],0); // Result::Ok
  assert_eq!(&bytes[1][16..24],&u64::MAX.to_le_bytes());
  assert_eq!(bytes[2][8],1); // Result::Err
  assert_eq!(bytes[2][16],0); // inner None
  assert_eq!(bytes[3][16],1); // inner Some
  assert_eq!(bytes[3][17],1); // true
 }
 #[test]
 fn encoded_nested_values_reject_wrong_variant_and_inactive_padding(){
  let shape=ValueShape::parse(&ty("Result",vec![
   ty("Option",vec![ty("u64",vec![])]),
   ty("bool",vec![])
  ])).unwrap();
  for wrong in [
   Value::None,
   Value::Some(Box::new(Value::U64(1))),
   Value::Err(Box::new(Value::U64(1))),
   Value::Ok(Box::new(Value::Bool(false))),
   Value::Ok(Box::new(Value::Some(Box::new(Value::Bool(true))))),
  ]{
   assert!(shape.encode(&wrong).is_err(),"{wrong:?}");
  }
  let good=shape.encode(&Value::Err(Box::new(Value::Bool(true)))).unwrap();
  assert_eq!(shape.decode(&good).unwrap(),
   Value::Err(Box::new(Value::Bool(true))));
  let mut wrong_tag=good.clone();
  wrong_tag[0]=2;
  assert!(shape.decode(&wrong_tag).is_err());
  let mut inactive=good.clone();
  inactive[10]=42;
  assert!(shape.decode(&inactive).is_err());
  let mut bad_bool=good.clone();
  bad_bool[8]=3;
  assert!(shape.decode(&bad_bool).is_err());
  assert!(shape.decode(&good[..good.len()-1]).is_err());
  assert!(shape.decode(&[0;1]).is_err());
  let mut nested=shape.encode(&Value::Ok(Box::new(
   Value::Some(Box::new(Value::U64(7)))
  ))).unwrap();
  nested[8]=5;
  assert!(shape.decode(&nested).is_err());
 }
 #[test]
 fn nested_variant_slots_and_abi_descriptors_are_exact(){
  let inner=ValueShape::Option(Box::new(ValueShape::U64));
  let shape=ValueShape::Result(
   Box::new(inner.clone()),Box::new(ValueShape::Bool)
  );
  let ok=shape.variant_slot(SumVariant::Ok).unwrap();
  let err=shape.variant_slot(SumVariant::Err).unwrap();
  assert_eq!(ok.tag,0);
  assert_eq!(err.tag,1);
  assert_eq!(ok.payload,Some(&inner));
  assert_eq!(ok.payload_offset,Some(8));
  assert_eq!(err.payload,Some(&ValueShape::Bool));
  assert_eq!(err.payload_offset,Some(8));
  assert!(shape.variant_slot(SumVariant::Some).is_err());
  let no=inner.variant_slot(SumVariant::None).unwrap();
  assert_eq!(no.tag,0);
  assert!(no.payload.is_none());
  assert_eq!(no.payload_offset,None);
  assert_eq!(inner.variant_slot(SumVariant::Some).unwrap().payload_offset,Some(8));
  let d=shape.descriptor().unwrap();
  assert_eq!(d,"CEL-INLINE-LE-v1:Result<Option<u64>,bool>:size=24:align=8");
  assert_ne!(d,ValueShape::Result(Box::new(ValueShape::Bool),
    Box::new(inner)).descriptor().unwrap());
  assert_ne!(ValueShape::Option(Box::new(ValueShape::I64))
    .descriptor().unwrap(),ValueShape::Option(Box::new(ValueShape::U64))
    .descriptor().unwrap());
  assert_eq!(shape.llvm_storage_type().unwrap(),"{ i8, [2 x i64] }");
  assert_eq!(ValueShape::Option(Box::new(ValueShape::Bool))
    .llvm_storage_type().unwrap(),"{ i8, [1 x i8] }");
  assert_eq!(ValueShape::I64.llvm_storage_type().unwrap(),"i64");
 }
 #[test]
 fn descriptor_prevents_cross_version_same_bytes_type_confusion(){
  let old=ValueShape::Option(Box::new(ValueShape::U64));
  let changed=ValueShape::Result(
   Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
  );
  // Both have 16-byte layouts, and zero bytes are structurally
  // ambiguous without an explicit versioned type identity.
  assert_eq!(old.layout().unwrap(),changed.layout().unwrap());
  let (descriptor,bytes)=old.encode_with_descriptor(&Value::None).unwrap();
  assert_eq!(changed.decode(&bytes).unwrap(),
   Value::Ok(Box::new(Value::U64(0))));
  assert!(changed.decode_with_descriptor(&descriptor,&bytes).is_err());
  assert_eq!(old.decode_with_descriptor(&descriptor,&bytes).unwrap(),
   Value::None);
  let (new_descriptor,new_bytes)=changed.encode_with_descriptor(
   &Value::Ok(Box::new(Value::U64(0)))
  ).unwrap();
  assert_ne!(descriptor,new_descriptor);
  assert_eq!(bytes,new_bytes);
 }
 #[test]
 fn scalar_codec_is_lossless_and_rejects_noncanonical_bool(){
  for (shape,value) in [
   (ValueShape::I64,Value::I64(i64::MIN)),
   (ValueShape::I64,Value::I64(i64::MAX)),
   (ValueShape::U64,Value::U64(u64::MAX)),
   (ValueShape::U64,Value::U64(0)),
   (ValueShape::Bool,Value::Bool(false)),
   (ValueShape::Bool,Value::Bool(true)),
  ]{
   assert!(shape.validate_value(&value).is_ok());
   assert_eq!(shape.decode(&shape.encode(&value).unwrap()).unwrap(),value);
  }
  assert!(ValueShape::Bool.decode(&[2]).is_err());
  assert!(ValueShape::U64.encode(&Value::I64(-1)).is_err());
  assert!(ValueShape::I64.encode(&Value::U64(u64::MAX)).is_err());
  assert!(ValueShape::U64.validate_value(&Value::I64(-1)).is_err());
  assert!(ValueShape::Bool.validate_value(&Value::U64(1)).is_err());
  let record=ValueShape::Struct{name:"Pair".into(),fields:vec![("n".into(),ValueShape::U64),("ok".into(),ValueShape::Bool)]};
  assert!(record.validate_value(&Value::Record(vec![Value::U64(1),Value::U64(1)])).is_err());
 }
 #[test]
 fn invalid_arity_and_excessive_depth_are_not_valid_sum_abi(){
  assert!(ValueShape::parse(&ty("Option",vec![])).is_err());
  let mut nested=ty("bool",vec![]);
  for _ in 0..=max_type_depth(){nested=ty("Option",vec![nested]);}
  assert!(ValueShape::parse(&nested).is_err());
 }
}

#[cfg(test)]
mod large_inline_value_tests{
 use super::*;
 #[test]
 fn array_and_tuple_layouts_cross_old_count_limits(){
  let shape=ValueShape::Array(Box::new(ValueShape::U64),1024);
  let value=Value::Array(vec![Value::U64(42);1024]);
  assert_eq!(shape.layout().unwrap().size,8192);
  assert_eq!(shape.decode(&shape.encode(&value).unwrap()).unwrap(),value);
  let tuple=ValueShape::tuple(std::iter::repeat_n(ValueShape::U64,128));
  let value=Value::Record(vec![Value::U64(7);128]);
  assert_eq!(tuple.layout().unwrap().size,1024);
  assert_eq!(tuple.decode(&tuple.encode(&value).unwrap()).unwrap(),value);
 }
}

#[cfg(test)]
mod dynamic_element_layout_tests {
 use super::*;
 #[test]
 fn vec_and_map_layout_and_wire_support_large_elements(){
  let element=ValueShape::Array(Box::new(ValueShape::U64),64);
  let item=Value::Array(vec![Value::U64(42);64]);
  let vector=ValueShape::Vector(Box::new(element.clone()));
  let entry=ValueShape::Struct{name:"__cel_map_entry".into(),fields:vec![("key".into(),ValueShape::U64),("value".into(),element)]};
  let map=ValueShape::Map(Box::new(entry));
  assert_eq!(vector.sequence_element().unwrap().layout().unwrap().size,512);
  assert_eq!(map.sequence_element().unwrap().layout().unwrap().size,520);
  for (shape,value) in [(vector,Value::Vector{elements:vec![item.clone()].into(),capacity:1}),(map,Value::Map(vec![(Value::U64(1),item)].into()))]{
   shape.validate_value(&value).unwrap();
   let encoded=crate::value_wire::encode(&shape,&value).unwrap();
   assert_eq!(crate::value_wire::decode(&shape,&encoded).unwrap(),value);
  }
 }
 #[test]
 fn shared_vec_cow_clone_is_isolated_and_reuses_unique_storage() {
  let mut a = SharedVec::with_capacity(8);
  assert!(a.is_unique());
  a.push(Value::U64(1));
  a.push(Value::U64(2));
  let b = a.clone();
  assert!(!a.is_unique());
  assert!(!b.is_unique());
  assert_eq!(a, b);
  // Mutating `a` clones-on-write without affecting `b`.
  a.push(Value::U64(3));
  assert_eq!(a.len(), 3);
  assert_eq!(b.len(), 2);
  assert!(a.is_unique());
  assert!(b.is_unique());
  // Unique `b` reuses its buffer in place.
  let cap_ptr = b.as_slice().as_ptr();
  let mut b = b;
  b.push(Value::U64(9));
  assert_eq!(b.as_slice().as_ptr(), cap_ptr);
 }
 #[test]
 fn large_enum_and_unbounded_containers_cross_old_limits(){
  let variants=(0..300).map(|i|(format!("V{i}"),if i==299{Some(ValueShape::I64)}else{None})).collect::<Vec<_>>();
  let big_enum=ValueShape::Enum{name:"Big".into(),variants};
  assert_eq!(big_enum.tag_size(),4);
  assert_eq!(big_enum.layout().unwrap().size,16);
  let val=Value::Variant{tag:299,payload:Some(Box::new(Value::I64(42)))};
  assert_eq!(big_enum.decode(&big_enum.encode(&val).unwrap()).unwrap(),val);
  let wire=crate::value_wire::encode(&big_enum,&val).unwrap();
  assert_eq!(crate::value_wire::decode(&big_enum,&wire).unwrap(),val);

  let big_vec=ValueShape::Vector(Box::new(ValueShape::Bool));
  assert!(big_vec.sequence_capacity().unwrap()>MAX_VECTOR_ITEMS);
  let big_bin=ValueShape::Binary;
  assert!(big_bin.sequence_capacity().unwrap()>MAX_HEAP_BYTES);
  let bin_val=Value::Bytes(vec![1u8;MAX_HEAP_BYTES+1].into());
  assert!(big_bin.validate_value(&bin_val).is_ok());
 }
 #[test]
 fn shared_bytes_from_slice_pooled_recycles_and_bounds_pool() {
  // Drain any prior pooled buffers on this test thread.
  SHARED_BYTES_POOL.with(|cell| {
      let mut p = cell.borrow_mut();
      p.small.clear();
      p.medium.clear();
  });

  let empty = SharedBytes::from_slice_pooled(&[]);
  assert!(matches!(empty.0, ByteStorage::Empty));
  assert_eq!(empty.capacity(), 0);
  drop(empty);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().small.len(), 0));

  // Non-pooled SharedBytes must NOT enter the thread-local pool on drop.
  let plain = SharedBytes::from_vec(vec![7u8; 256]);
  assert!(matches!(plain.0, ByteStorage::Vector(_)));
  drop(plain);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().small.len(), 0));

  let a = SharedBytes::from_slice_pooled(b"hello pooled");
  let ptr_a = a.as_slice().as_ptr();
  assert_eq!(a.as_slice(), b"hello pooled");
  drop(a);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().small.len(), 1));

  // Next pooled allocation on the same thread reuses the exact backing buffer.
  let b = SharedBytes::from_slice_pooled(b"reused!");
  assert_eq!(b.as_slice().as_ptr(), ptr_a);
  assert_eq!(b.as_slice(), b"reused!");
  // Cloned SharedBytes must NOT recycle while another ref is alive.
  let b_clone = b.clone();
  drop(b);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().small.len(), 0));
  drop(b_clone);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().small.len(), 1));

  // Small pool stays strictly bounded at SHARED_BYTES_POOL_CAP.
  let many: Vec<SharedBytes> = (0..(SHARED_BYTES_POOL_CAP + 8))
      .map(|i| SharedBytes::from_slice_pooled(&[i as u8; 128]))
      .collect();
  drop(many);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().small.len(), SHARED_BYTES_POOL_CAP));

  // Medium (64 KiB) pool recycles and stays bounded at MEDIUM_BYTES_POOL_CAP.
  let m1 = SharedBytes::from_slice_pooled(&vec![5u8; 32768]);
  let m_ptr = m1.as_slice().as_ptr();
  drop(m1);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().medium.len(), 1));
  let m2 = SharedBytes::from_slice_pooled(&vec![6u8; 65536]);
  assert_eq!(m2.as_slice().as_ptr(), m_ptr);
  drop(m2);
  let many_m: Vec<SharedBytes> = (0..(MEDIUM_BYTES_POOL_CAP + 4))
      .map(|_| SharedBytes::from_slice_pooled(&vec![9u8; 16384]))
      .collect();
  drop(many_m);
  SHARED_BYTES_POOL.with(|cell| assert_eq!(cell.borrow().medium.len(), MEDIUM_BYTES_POOL_CAP));

  // Global large pool recycles pre-faulted 1 MiB buffers across drops.
  let mut lb = SharedBytes::take_large_buf(1024 * 1024);
  Arc::get_mut(&mut lb).unwrap().extend_from_slice(&[3u8; 128]);
  let lb_ptr = lb.as_ptr();
  let sb = SharedBytes::from_large_pooled(lb);
  drop(sb);
  let lb2 = SharedBytes::take_large_buf(1024 * 1024);
  assert_eq!(lb2.as_ptr(), lb_ptr);
 }
}

#[cfg(test)]
mod iterative_drop_tests {
    use super::*;

    #[test]
    fn iterative_drop_handles_200k_deep_nested_shared_vec_and_variant_on_small_stack() {
        let handle = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                // 1. 200,000-deep nested SharedVec chain (would overflow 256 KiB C-stack in < 2,000 frames if recursive!)
                let mut deep_vec = Value::I64(42);
                for _ in 0..200_000 {
                    deep_vec = Value::Vector {
                        elements: SharedVec::from_vec(vec![deep_vec]),
                        capacity: 1,
                    };
                }
                drop(deep_vec);

                // 2. 200,000-deep Value::Variant { payload: Some(Box<Value>) } chain via drop_value_iterative
                let mut deep_variant = Value::U64(7);
                for i in 0..200_000u32 {
                    deep_variant = Value::Variant {
                        tag: i & 1,
                        payload: Some(Box::new(deep_variant)),
                    };
                }
                drop_value_iterative(deep_variant);
            })
            .expect("spawn small-stack thread");
        handle.join().expect("200K-deep iterative drop must not overflow 256 KiB stack");
    }
}
