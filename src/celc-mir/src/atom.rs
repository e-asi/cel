//! Process-local, bounded Atom identity shared by logical MIR/VM and JIT.
//! Atom IDs never move or get recycled during the registry's lifetime.
//! Only the UTF-8 name may cross serialized or separately linked image ABIs.
use std::collections::{HashMap,hash_map::RandomState};
use std::fmt;
use std::hash::BuildHasher;
use std::num::NonZeroU64;
use std::sync::{OnceLock,RwLock,atomic::{AtomicUsize,Ordering}};

const SHARD_BITS:u32=6;
const SHARDS:usize=1<<SHARD_BITS;
const INDEX_BITS:u32=32;
const LEN_SHIFT:u32=SHARD_BITS+INDEX_BITS;
const INDEX_MASK:u64=(1u64<<INDEX_BITS)-1;
const SHARD_MASK:u64=(SHARDS-1) as u64;
/// Default process-wide name count. Configurable before the first registry
/// access. There is no separate total name byte quota.
pub const DEFAULT_MAX_ATOMS:usize=1_048_576;
pub const MAX_REPRESENTABLE_ATOMS:u64=INDEX_MASK*(SHARDS as u64);
static LIMIT:OnceLock<usize>=OnceLock::new();

pub fn validate_limit(limit:usize)->Result<(),AtomError>{
    if limit==0||limit as u64>MAX_REPRESENTABLE_ATOMS{return Err(AtomError::InvalidLimit);}
    Ok(())
}
/// Freeze the count limit before creating the registry.
pub fn configure_limit(limit:usize)->Result<(),AtomError>{
    validate_limit(limit)?;
    if *LIMIT.get_or_init(||limit)!=limit{return Err(AtomError::AlreadyConfigured);}
    Ok(())
}
pub fn configured_limit()->usize{*LIMIT.get_or_init(||DEFAULT_MAX_ATOMS)}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum AtomError{TooLong,Quota,Allocation,InvalidLimit,AlreadyConfigured}
impl fmt::Display for AtomError{
    fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{
        f.write_str(match self{
            Self::TooLong=>"atom exceeds 255 UTF-8 bytes",
            Self::Quota=>"atom registry quota exceeded",
            Self::Allocation=>"atom registry allocation failed",
            Self::InvalidLimit=>"max-atoms must be positive and fit the AtomId index space",
            Self::AlreadyConfigured=>"atom registry limit is already configured",
        })
    }
}
impl std::error::Error for AtomError{}

/// Opaque, nonzero machine word. Low bits select a shard, the next bits
/// select a never-reused entry, and the high byte caches the name length.
/// Caching the length lets metering/validation avoid a name-table lookup.
#[repr(transparent)]
#[derive(Clone,Copy,PartialEq,Eq,Hash)]
pub struct AtomId(NonZeroU64);

const PAGE_SIZE:usize=256;
type Directory<T>=Box<[OnceLock<T>]>;
type NamePage=Directory<&'static str>;
type Level1=Directory<NamePage>;
type Level2=Directory<Level1>;
type Root=Directory<Level2>;
fn directory<T>(cell:&OnceLock<Directory<T>>)->Result<&[OnceLock<T>],AtomError>{
    if cell.get().is_none(){
        let mut entries=Vec::new();
        entries.try_reserve_exact(PAGE_SIZE).map_err(|_|AtomError::Allocation)?;
        entries.resize_with(PAGE_SIZE,OnceLock::new);
        // The shard's writer serializes directory initialization.
        assert!(cell.set(entries.into_boxed_slice()).is_ok());
    }
    Ok(cell.get().expect("published directory"))
}
#[derive(Default)]
struct Forward{
    ids:HashMap<&'static str,AtomId>,
    count:usize,
}
#[derive(Default)]
struct Shard{
    name_bytes:AtomicUsize,
    forward:RwLock<Forward>,
    root:OnceLock<Root>,
}
impl Shard{
    fn existing(&self,name:&str)->Option<AtomId>{
        self.forward.read().unwrap_or_else(|e|e.into_inner()).ids.get(name).copied()
    }
    /// Sparse radix directories cover the entire local 32-bit index space.
    /// Only populated pages are allocated; reverse lookup takes no lock.
    fn name(&self,index:usize)->Option<&'static str>{
        if index as u64>=INDEX_MASK{return None;}
        self.root.get()?.get((index>>24)&255)?.get()?
            .get((index>>16)&255)?.get()?
            .get((index>>8)&255)?.get()?
            .get(index&255)?.get().copied()
    }
    fn insert(&self,shard:usize,name:&str,total:&AtomicUsize,limit:usize)->Result<AtomId,AtomError>{
        let mut forward=self.forward.write().unwrap_or_else(|e|e.into_inner());
        if let Some(&id)=forward.ids.get(name){return Ok(id);}
        if total.load(Ordering::Relaxed)>=limit||forward.count as u64>=INDEX_MASK{return Err(AtomError::Quota);}
        // Reserve storage before admission. No per-shard or name-byte quota.
        forward.ids.try_reserve(1).map_err(|_|AtomError::Allocation)?;
        let at=forward.count;
        let top=directory(&self.root)?;
        let mid=directory(&top[(at>>24)&255])?;
        let low=directory(&mid[(at>>16)&255])?;
        let page=directory(&low[(at>>8)&255])?;
        let cell=&page[at&255];
        debug_assert!(cell.get().is_none());
        let mut owned=String::new();
        owned.try_reserve_exact(name.len()).map_err(|_|AtomError::Allocation)?;
        owned.push_str(name);
        // One global atomic admission per new name, not per Atom access.
        let mut count = total.load(Ordering::Acquire);
        loop {
            if count >= limit { return Err(AtomError::Quota); }
            match total.compare_exchange_weak(count, count + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(actual) => count = actual,
            }
        }
        let index=(at+1) as u64;
        let raw=((name.len() as u64)<<LEN_SHIFT)|(index<<SHARD_BITS)|shard as u64;
        let id=AtomId(NonZeroU64::new(raw).expect("nonzero atom index"));
        let name:&'static str=Box::leak(owned.into_boxed_str());
        assert!(cell.set(name).is_ok());
        self.name_bytes.fetch_add(name.len(),Ordering::Relaxed);
        forward.ids.insert(name,id);
        forward.count+=1;
        Ok(id)
    }
}
struct Table{
    hash:RandomState,
    shards:[Shard;SHARDS],
    total:AtomicUsize,
    limit:usize,
}
fn table()->&'static Table{
    static TABLE:OnceLock<Table>=OnceLock::new();
    TABLE.get_or_init(||Table{
        hash:RandomState::new(),shards:std::array::from_fn(|_|Shard::default()),
        total:AtomicUsize::new(0),limit:configured_limit(),
    })
}
/// UTF-8 payload retained for interned names, excluding index allocations.
pub fn atom_name_bytes()->usize{table().shards.iter().map(|s|s.name_bytes.load(Ordering::Relaxed)).sum()}
pub fn atom_count()->usize{table().total.load(Ordering::Acquire)}

thread_local! {
    static TLS_SCHEDULER_WORKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub struct SchedulerCountGuard {
    prev: usize,
}

impl Drop for SchedulerCountGuard {
    fn drop(&mut self) {
        let _ = TLS_SCHEDULER_WORKERS.try_with(|c| c.set(self.prev));
    }
}

#[inline]
pub fn enter_scheduler_count(workers: usize) -> SchedulerCountGuard {
    let w = workers.max(1);
    let prev = TLS_SCHEDULER_WORKERS
        .try_with(|c| {
            let old = c.get();
            c.set(w);
            old
        })
        .unwrap_or(0);
    SchedulerCountGuard { prev }
}

#[inline]
pub fn set_worker_scheduler_count(workers: usize) {
    let w = workers.max(1);
    let _ = TLS_SCHEDULER_WORKERS.try_with(|c| {
        if c.get() != w {
            c.set(w);
        }
    });
}

#[inline]
pub fn scheduler_count() -> usize {
    let tls = TLS_SCHEDULER_WORKERS.try_with(|c| c.get()).unwrap_or(0);
    if tls > 0 {
        return tls;
    }
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .max(1)
}
impl AtomId{
    pub fn try_intern(name:&str)->Result<Self,AtomError>{
        if name.len()>celc_parser::MAX_ATOM_BYTES{return Err(AtomError::TooLong);}
        let t=table();
        let index=t.hash.hash_one(name) as usize&(SHARDS-1);
        let shard=&t.shards[index];
        if let Some(id)=shard.existing(name){return Ok(id);}
        shard.insert(index,name,&t.total,t.limit)
    }
    /// Name lookup without allocating a missing name.
    pub fn existing(name:&str)->Option<Self>{
        if name.len()>celc_parser::MAX_ATOM_BYTES{return None;}
        let t=table();
        let index=t.hash.hash_one(name) as usize&(SHARDS-1);
        t.shards[index].existing(name)
    }
    #[inline] pub fn raw(self)->u64{self.0.get()}
    #[inline] pub fn len(self)->usize{((self.raw()>>LEN_SHIFT)&255) as usize}
    #[inline] pub fn is_empty(self)->bool{self.len()==0}
    fn name_at(self)->Option<&'static str>{
        let raw=self.raw();
        if raw>>(LEN_SHIFT+8)!=0{return None;}
        let index=((raw>>SHARD_BITS)&INDEX_MASK).checked_sub(1)? as usize;
        let shard=(raw&SHARD_MASK) as usize;
        let name=table().shards[shard].name(index)?;
        (name.len()==self.len()).then_some(name)
    }
    /// Only the local registry can validate a raw JIT slot. This must not
    /// be used to interpret persisted IDs or IDs from another process.
    pub fn from_raw(raw:u64)->Option<Self>{
        let id=Self(NonZeroU64::new(raw)?);
        id.name_at().map(|_|id)
    }
    pub fn as_str(self)->&'static str{
        self.name_at().expect("AtomId must originate from the live registry")
    }
}
impl fmt::Debug for AtomId{
    fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{fmt::Debug::fmt(self.as_str(),f)}
}
impl fmt::Display for AtomId{
    fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.write_str(self.as_str())}
}
impl AsRef<str> for AtomId{fn as_ref(&self)->&str{self.as_str()}}
impl std::ops::Deref for AtomId{type Target=str;fn deref(&self)->&str{self.as_str()}}
/// Rust host convenience for trusted constant/test names. All compiler,
/// deserialization and dynamic input paths must use try_intern instead.
impl From<&str> for AtomId{fn from(name:&str)->Self{Self::try_intern(name).expect("trusted Atom name")}}
impl From<String> for AtomId{fn from(name:String)->Self{Self::from(name.as_str())}}
impl From<std::sync::Arc<str>> for AtomId{fn from(name:std::sync::Arc<str>)->Self{Self::from(name.as_ref())}}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn identity_is_a_machine_word_and_does_not_depend_on_name_storage(){
        assert_eq!(std::mem::size_of::<AtomId>(),8);
        let a=AtomId::try_intern("状态").unwrap();
        let owned=String::from("状态");
        let b=AtomId::try_intern(&owned).unwrap();
        assert_eq!(a,b);
        assert_ne!(a,AtomId::try_intern("ready").unwrap());
        assert_eq!(a.len(),6);
        assert_eq!(a.as_str(),"状态");
        assert_eq!(AtomId::from_raw(a.raw()),Some(a));
        assert!(AtomId::from_raw(a.raw()^(1<<LEN_SHIFT)).is_none());
        assert!(AtomId::from_raw(0).is_none());
        assert!(AtomId::from_raw(u64::MAX).is_none());
        assert!(AtomId::try_intern(&"x".repeat(256)).is_err());
        assert!(AtomId::existing("unregistered-test-name-a6e41").is_none());
    }
    #[test]
    fn concurrent_interning_retains_exactly_one_identity(){
        let threads=(0..8).map(|_|std::thread::spawn(||{
            (0..128).map(|n|AtomId::try_intern(&format!("atom-concurrent-{n}")).unwrap()).collect::<Vec<_>>()
        })).collect::<Vec<_>>();
        let results=threads.into_iter().map(|t|t.join().unwrap()).collect::<Vec<_>>();
        assert!(results.windows(2).all(|pair|pair[0]==pair[1]));
    }
    #[test]
    fn global_quota_is_shared_and_existing_names_remain_valid(){
        let a=Shard::default();let b=Shard::default();
        let total=AtomicUsize::new(0);
        let id=a.insert(0,"a",&total,2).unwrap();
        b.insert(1,"a much longer name",&total,2).unwrap();
        assert_eq!(a.insert(0,"a",&total,2).unwrap().raw(),id.raw());
        assert!(matches!(b.insert(1,"c",&total,2),Err(AtomError::Quota)));
        assert_eq!(total.load(Ordering::Relaxed),2);
        assert_eq!(a.name(0),Some("a"));
        assert_eq!(b.name(0),Some("a much longer name"));
        assert_eq!(b.name(1),None);
    }
    #[test]
    fn radix_pages_grow_beyond_old_per_shard_limit(){
        let shard=Shard::default();let total=AtomicUsize::new(0);
        for i in 0..17_000{shard.insert(0,&format!("page-test-{i}"),&total,20_000).unwrap();}
        assert_eq!(shard.name(16_999),Some("page-test-16999"));
        assert_eq!(total.load(Ordering::Relaxed),17_000);
    }
    #[test]
    fn concurrent_admission_does_not_overshoot_global_quota(){
        let total=AtomicUsize::new(0);
        std::thread::scope(|scope|{
            for shard in 0..8{
                let total=&total;
                scope.spawn(move ||{
                    let local=Shard::default();
                    for i in 0..100{let _=local.insert(shard,&format!("{shard}-{i}"),total,123);}
                });
            }
        });
        assert_eq!(total.load(Ordering::Acquire),123);
    }
    #[test]
    fn count_limit_validation_rejects_zero_and_unrepresentable_values(){
        assert!(validate_limit(0).is_err());
        assert!(validate_limit(DEFAULT_MAX_ATOMS).is_ok());
        assert!(validate_limit(10_000_000).is_ok());
        if let Ok(too_large)=usize::try_from(MAX_REPRESENTABLE_ATOMS+1){
            assert!(validate_limit(too_large).is_err());
        }
    }
}
