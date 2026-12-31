//! Bounded sharded shared table (ETS-inspired), without transactions/indexes.
pub mod bag;
pub mod ets;
pub mod cache;
pub mod zset;
mod bplus_tree;
mod fast_hash;
mod hw_limits;
pub mod ordered_set;
pub mod small_bytes;
pub mod snapshots;
pub use fast_hash::FastBuildHasher;
pub use hashbrown;
pub use small_bytes::SmallBytes;

thread_local! {
 static ACTIVE_CALLBACK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
 static ACTIVE_CALLBACK_TABLES: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct ReentrancyGuard {
 addr: usize,
}
impl ReentrancyGuard {
 fn enter(addr: usize) -> Self {
  let _ = ACTIVE_CALLBACK_TABLES.try_with(|list| {
   let mut list = list.borrow_mut();
   assert!(
    !list.contains(&addr),
    "re-entrant ShardedTable access inside with()/update() callback would deadlock"
   );
   list.push(addr);
  });
  let _ = ACTIVE_CALLBACK_DEPTH.try_with(|d| d.set(d.get() + 1));
  Self { addr }
 }
}
impl Drop for ReentrancyGuard {
 fn drop(&mut self) {
  let _ = ACTIVE_CALLBACK_DEPTH.try_with(|d| d.set(d.get().saturating_sub(1)));
  let _ = ACTIVE_CALLBACK_TABLES.try_with(|list| {
   let mut list = list.borrow_mut();
   if let Some(pos) = list.iter().rposition(|&a| a == self.addr) {
    list.swap_remove(pos);
   }
  });
 }
}
#[inline]
fn assert_not_reentrant(addr: usize) {
 let active = ACTIVE_CALLBACK_DEPTH.try_with(|d| d.get()).unwrap_or(0);
 if active == 0 {
  return;
 }
 let _ = ACTIVE_CALLBACK_TABLES.try_with(|list| {
  assert!(
   !list.borrow().contains(&addr),
   "re-entrant ShardedTable access inside with()/update() callback would deadlock"
  );
 });
}
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize,Ordering};
use std::sync::{RwLock,RwLockReadGuard,RwLockWriteGuard};
fn read<T>(m:&RwLock<T>)->RwLockReadGuard<'_,T>{
 m.read().unwrap_or_else(|p|p.into_inner())
}
fn write<T>(m:&RwLock<T>)->RwLockWriteGuard<'_,T>{
 m.write().unwrap_or_else(|p|p.into_inner())
}
fn release_guest<T>(value:T){
 if let Err(payload)=std::panic::catch_unwind(
  std::panic::AssertUnwindSafe(||drop(value))
 ){
  // A panicking guest destructor can itself carry a native panic
  // payload with a throwing Drop. Keep both levels outside locks.
  let _=std::panic::catch_unwind(
   std::panic::AssertUnwindSafe(||drop(payload))
  );
 }
}
#[derive(Debug,PartialEq,Eq)]
pub enum TableError<V>{Full(V)}
/// A capacity claim must be rolled back if K::Hash / K::Eq panics
/// during HashMap insertion after the atomic count was incremented.
struct CapacityReservation<'a>{
 count:&'a AtomicUsize,committed:bool,
}
impl Drop for CapacityReservation<'_>{
 fn drop(&mut self){
  if !self.committed{
   self.count.fetch_sub(1,Ordering::AcqRel);
  }
 }
}
#[repr(align(64))]
pub(crate) struct AlignedAtomicUsize(pub(crate) AtomicUsize);

#[repr(align(64))]
pub(crate) struct AlignedShard<T>(pub(crate) RwLock<T>);

const READER_STRIPES: usize = 32;
const WRITER_BIT: usize = 1;
const WAITER_UNIT: usize = 2;
static NEXT_STRIPE: AtomicUsize = AtomicUsize::new(0);
static SPIN_LIMIT: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
thread_local! {
    static THREAD_STRIPE: usize = NEXT_STRIPE.fetch_add(1, Ordering::AcqRel) & (READER_STRIPES - 1);
}
#[inline(always)]
fn thread_stripe() -> usize {
    THREAD_STRIPE.try_with(|&s| s).unwrap_or(0)
}
#[inline(always)]
fn spin_limit() -> u32 {
    *SPIN_LIMIT.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        if cpus <= 2 { 8 } else { 64 }
    })
}

pub(crate) struct StripedRwLock<T> {
    readers: [AlignedAtomicUsize; READER_STRIPES],
    /// Bit 0: writer active (`WRITER_BIT`); upper bits: blocked waiter count (`WAITER_UNIT`).
    /// Packing both in one atomic word lets `StripedWriteGuard::drop` clear the writer bit and
    /// observe waiters in a single `AcqRel` RMW without a second `SeqCst` store-load fence.
    state: AtomicUsize,
    wait_mu: std::sync::Mutex<()>,
    wait_cv: std::sync::Condvar,
    write_mutex: std::sync::Mutex<()>,
    data: std::cell::UnsafeCell<T>,
}

unsafe impl<T: Send> Send for StripedRwLock<T> {}
unsafe impl<T: Send + Sync> Sync for StripedRwLock<T> {}

pub(crate) struct StripedReadGuard<'a, T> {
    lock: &'a StripedRwLock<T>,
    slot: usize,
}

impl<T> std::ops::Deref for StripedReadGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> Drop for StripedReadGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        let prev = self.lock.readers[self.slot].0.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 && (self.lock.state.load(Ordering::SeqCst) & !WRITER_BIT) != 0 {
            let _g = self.lock.wait_mu.lock().unwrap_or_else(|p| p.into_inner());
            self.lock.wait_cv.notify_all();
        }
    }
}

pub(crate) struct StripedWriteGuard<'a, T> {
    lock: &'a StripedRwLock<T>,
    _guard: std::sync::MutexGuard<'a, ()>,
}

impl<T> std::ops::Deref for StripedWriteGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> std::ops::DerefMut for StripedWriteGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for StripedWriteGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        let prev = self.lock.state.fetch_and(!WRITER_BIT, Ordering::AcqRel);
        if (prev & !WRITER_BIT) != 0 {
            let _g = self.lock.wait_mu.lock().unwrap_or_else(|p| p.into_inner());
            self.lock.wait_cv.notify_all();
        }
    }
}

impl<T> StripedRwLock<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            readers: [const { AlignedAtomicUsize(AtomicUsize::new(0)) }; READER_STRIPES],
            state: AtomicUsize::new(0),
            wait_mu: std::sync::Mutex::new(()),
            wait_cv: std::sync::Condvar::new(),
            write_mutex: std::sync::Mutex::new(()),
            data: std::cell::UnsafeCell::new(value),
        }
    }

    #[cold]
    fn wait_event(&self, mut still_blocked: impl FnMut() -> bool) {
        self.state.fetch_add(WAITER_UNIT, Ordering::SeqCst);
        let mut g = self.wait_mu.lock().unwrap_or_else(|p| p.into_inner());
        if still_blocked() {
            let (ng, _) = self
                .wait_cv
                .wait_timeout(g, std::time::Duration::from_millis(1))
                .unwrap_or_else(|p| p.into_inner());
            g = ng;
        }
        drop(g);
        self.state.fetch_sub(WAITER_UNIT, Ordering::Release);
    }

    #[cold]
    fn read_contended(&self, slot: usize) -> StripedReadGuard<'_, T> {
        let prev = self.readers[slot].0.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 && (self.state.load(Ordering::SeqCst) & !WRITER_BIT) != 0 {
            let _g = self.wait_mu.lock().unwrap_or_else(|p| p.into_inner());
            self.wait_cv.notify_all();
        }
        let max_spins = spin_limit();
        let mut spins = 0u32;
        loop {
            while (self.state.load(Ordering::Acquire) & WRITER_BIT) != 0 {
                if spins < max_spins {
                    std::hint::spin_loop();
                } else if spins < max_spins + 16 {
                    std::thread::yield_now();
                } else {
                    self.wait_event(|| (self.state.load(Ordering::Acquire) & WRITER_BIT) != 0);
                }
                spins = spins.saturating_add(1);
            }
            self.readers[slot].0.fetch_add(1, Ordering::SeqCst);
            if (self.state.load(Ordering::SeqCst) & WRITER_BIT) == 0 {
                return StripedReadGuard { lock: self, slot };
            }
            let prev = self.readers[slot].0.fetch_sub(1, Ordering::SeqCst);
            if prev == 1 && (self.state.load(Ordering::SeqCst) & !WRITER_BIT) != 0 {
                let _g = self.wait_mu.lock().unwrap_or_else(|p| p.into_inner());
                self.wait_cv.notify_all();
            }
        }
    }

    /// Fast non-reentrant striped read lock (zero per-op TLS re-entrancy bookkeeping).
    #[inline(always)]
    pub(crate) fn read(&self) -> StripedReadGuard<'_, T> {
        let slot = thread_stripe();
        self.readers[slot].0.fetch_add(1, Ordering::SeqCst);
        if (self.state.load(Ordering::SeqCst) & WRITER_BIT) == 0 {
            return StripedReadGuard { lock: self, slot };
        }
        self.read_contended(slot)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn try_read(&self) -> Option<StripedReadGuard<'_, T>> {
        if (self.state.load(Ordering::Acquire) & WRITER_BIT) != 0 {
            return None;
        }
        let slot = thread_stripe();
        self.readers[slot].0.fetch_add(1, Ordering::SeqCst);
        if (self.state.load(Ordering::SeqCst) & WRITER_BIT) == 0 {
            return Some(StripedReadGuard { lock: self, slot });
        }
        let prev = self.readers[slot].0.fetch_sub(1, Ordering::SeqCst);
        if prev == 1 && (self.state.load(Ordering::SeqCst) & !WRITER_BIT) != 0 {
            let _g = self.wait_mu.lock().unwrap_or_else(|p| p.into_inner());
            self.wait_cv.notify_all();
        }
        None
    }

    #[inline]
    pub(crate) fn write(&self) -> StripedWriteGuard<'_, T> {
        let guard = self.write_mutex.lock().unwrap_or_else(|p| p.into_inner());
        self.state.fetch_or(WRITER_BIT, Ordering::SeqCst);
        let limit = NEXT_STRIPE.load(Ordering::Acquire).clamp(1, READER_STRIPES);
        let max_spins = spin_limit();
        let mut spins = 0u32;
        for r in &self.readers[..limit] {
            while r.0.load(Ordering::SeqCst) != 0 {
                if spins < max_spins {
                    std::hint::spin_loop();
                } else if spins < max_spins + 16 {
                    std::thread::yield_now();
                } else {
                    self.wait_event(|| r.0.load(Ordering::SeqCst) != 0);
                }
                spins = spins.saturating_add(1);
            }
        }
        StripedWriteGuard { lock: self, _guard: guard }
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }
}


pub(crate) const ROW_LEASE_CHUNK: usize = 512;
pub(crate) const BYTE_LEASE_CHUNK: usize = 256 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) struct NeedsReclaim;

#[derive(Default, Debug)]
pub(crate) struct ShardLease {
    pub(crate) credit: usize,
}

#[repr(align(64))]
pub(crate) struct ShardLive {
    pub(crate) rows: AtomicUsize,
    pub(crate) bytes: AtomicUsize,
}

impl ShardLive {
    pub(crate) const fn new() -> Self {
        Self {
            rows: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
        }
    }
}

pub(crate) struct ChunkedQuota {
    leased: AlignedAtomicUsize,
    limit: usize,
    default_chunk: usize,
}

impl ChunkedQuota {
    pub(crate) fn new(limit: usize, shards: usize, default_chunk: usize) -> Self {
        let effective_chunk = if limit == usize::MAX {
            default_chunk
        } else {
            (limit / shards.saturating_mul(2).max(1)).clamp(1, default_chunk)
        };
        Self {
            leased: AlignedAtomicUsize(AtomicUsize::new(0)),
            limit,
            default_chunk: effective_chunk,
        }
    }

    #[inline]
    pub(crate) fn try_take(
        &self,
        lease: &mut ShardLease,
        needed: usize,
        greedy: bool,
    ) -> Result<(), NeedsReclaim> {
        if needed == 0 {
            return Ok(());
        }
        if lease.credit >= needed {
            lease.credit -= needed;
            return Ok(());
        }
        if needed > self.limit {
            return Err(NeedsReclaim);
        }
        let shortfall = needed - lease.credit;
        let mut actual_take = 0usize;
        let updated = self
            .leased
            .0
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |cur| {
                let avail = self.limit.checked_sub(cur)?;
                if avail < shortfall {
                    return None;
                }
                let take = if !greedy || avail <= self.limit / 4 {
                    shortfall
                } else {
                    avail.min(shortfall.max(self.default_chunk))
                };
                actual_take = take;
                cur.checked_add(take)
            });
        match updated {
            Ok(_) => {
                lease.credit += actual_take;
                lease.credit -= needed;
                Ok(())
            }
            Err(_) => Err(NeedsReclaim),
        }
    }

    #[inline]
    pub(crate) fn release(&self, lease: &mut ShardLease, amount: usize) {
        if amount == 0 {
            return;
        }
        let new_credit = lease.credit.saturating_add(amount);
        let cap = self.default_chunk.saturating_mul(2);
        if new_credit > cap {
            let give_back = new_credit - self.default_chunk;
            lease.credit = self.default_chunk;
            self.leased.0.fetch_sub(give_back, Ordering::AcqRel);
        } else {
            lease.credit = new_credit;
        }
    }

    #[inline]
    pub(crate) fn flush(&self, lease: &mut ShardLease) {
        let credit = std::mem::take(&mut lease.credit);
        if credit > 0 {
            self.leased.0.fetch_sub(credit, Ordering::AcqRel);
        }
    }

    #[inline]
    pub(crate) fn release_global(&self, amount: usize) {
        if amount > 0 {
            self.leased.0.fetch_sub(amount, Ordering::AcqRel);
        }
    }

    #[inline]
    pub(crate) fn reset(&self) {
        self.leased.0.store(0, Ordering::Release);
    }
}

pub struct ShardedTable<K,V>{
 shards:Vec<AlignedShard<HashMap<K,V,FastBuildHasher>>>,
 // Per-table randomly seeded fast hasher shared by shard selection and maps.
 shard_hash:FastBuildHasher,
 size:AtomicUsize,max_entries:usize,
}
impl<K:Hash+Eq,V> ShardedTable<K,V>{
 pub fn new(shards:usize,max_entries:usize)->Self{
  assert!(shards>0);
  let hasher=FastBuildHasher::new();
  Self{shards:(0..shards).map(|_|AlignedShard(RwLock::new(HashMap::with_hasher(hasher)))).collect(),
   shard_hash:hasher,
   size:AtomicUsize::new(0),max_entries}
 }
 #[inline(always)]
 fn shard<Q:Hash+?Sized>(&self,key:&Q)->usize{
  self.shard_hash.shard_index(key,self.shards.len())
 }
 pub fn len(&self)->usize{self.size.load(Ordering::Acquire)}
 pub fn is_empty(&self)->bool{self.len()==0}
 pub fn insert(&self,key:K,value:V)->Result<Option<V>,TableError<V>>{
  assert_not_reentrant(self as *const Self as usize);
  let mut map=write(&self.shards[self.shard(&key)].0);
  if let Some(existing)=map.get_mut(&key){
   // HashMap::insert on an existing key discards the NEW key while
   // the shard write lock is held. Native key Drop may reenter table.
   let previous=std::mem::replace(existing,value);
   drop(map);
   drop(key);
   return Ok(Some(previous));
  }
  loop{
   let count=self.size.load(Ordering::Acquire);
   if count>=self.max_entries{
    // A rejected KEY may own native guest Drop glue that re-enters
    // this shard. Release the write guard before destroying the key.
    drop(map);
    drop(key);
    return Err(TableError::Full(value));
   }
   if self.size.compare_exchange_weak(count,count+1,
    Ordering::AcqRel,Ordering::Acquire).is_ok(){break;}
  }
  let mut reservation=CapacityReservation{
   count:&self.size,committed:false
  };
  let replaced=map.insert(key,value);
  // This key was not present before admission, so a replacement here
  // would indicate a broken Hash/Eq contract. Fail without masking it.
  debug_assert!(replaced.is_none());
  reservation.committed=true;
  Ok(replaced)
 }
 pub fn remove(&self,key:&K)->Option<V>{
  assert_not_reentrant(self as *const Self as usize);
  let mut map=write(&self.shards[self.shard(key)].0);
  // Remove the owned key WITHOUT destructing it under the shard lock.
  let entry=map.remove_entry(key);
  if entry.is_some(){
   self.size.fetch_sub(1,Ordering::AcqRel);
   if map.is_empty() && map.capacity() >= 8192 {
    *map=HashMap::with_hasher(self.shard_hash);
   }
  }
  drop(map);
  entry.map(|(owned,value)|{
   drop(owned);
   value
  })
 }
 /// Remove every entry, releasing arbitrary user key/value destructors
 /// OUTSIDE every shard mutex. Each shard is atomically emptied, but
 /// concurrent writers may add fresh entries before the method returns:
 /// this is not a whole-table linearizable snapshot or transaction.
 ///
 /// Returns the number of removed entries. A panicking native Drop in
 /// one entry cannot prevent attempts to reclaim subsequent entries.
 pub fn clear(&self)->usize{
  assert_not_reentrant(self as *const Self as usize);
  let mut removed=0usize;
  for shard in &self.shards{
   let old={
    let mut map=write(&shard.0);
    let old=std::mem::replace(&mut *map,HashMap::with_hasher(self.shard_hash));
    self.size.fetch_sub(old.len(),Ordering::AcqRel);
    old
   };
   removed+=old.len();
   for (key,value) in old{
    // Capture each destructor independently so one guest panic does
    // not strand unrelated native image pins in the removed shard.
    release_guest(key);
    release_guest(value);
   }
  }
  removed
 }
 pub fn with<R>(&self,key:&K,f:impl FnOnce(Option<&V>)->R)->R{
  let _guard=ReentrancyGuard::enter(self as *const Self as usize);
  let map=read(&self.shards[self.shard(key)].0);
  f(map.get(key))
 }
 /// Returns an owned copy without keeping a shard lock during
 /// user processing. Prefer this to re-entering the table from with().
 pub fn get_cloned(&self,key:&K)->Option<V> where V:Clone{
  assert_not_reentrant(self as *const Self as usize);
  let map=read(&self.shards[self.shard(key)].0);
  map.get(key).cloned()
 }
 /// Callback executes under a shard WRITE lock. Never re-enter this
 /// table from inside the callback or block on another Actor.
 pub fn update<R>(&self,key:&K,f:impl FnOnce(Option<&mut V>)->R)->R{
  let _guard=ReentrancyGuard::enter(self as *const Self as usize);
  let mut map=write(&self.shards[self.shard(key)].0);
  f(map.get_mut(key))
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::hash::Hasher;
 use std::sync::Arc;
 struct LockProbeKey {
  id:u64,
  table:Option<std::sync::Weak<ShardedTable<LockProbeKey,usize>>>,
  dropped:Arc<AtomicUsize>,
 }
 impl PartialEq for LockProbeKey{
  fn eq(&self,other:&Self)->bool{self.id==other.id}
 }
 impl Eq for LockProbeKey{}
 impl Hash for LockProbeKey{
  fn hash<H:Hasher>(&self,state:&mut H){self.id.hash(state);}
 }
 impl Drop for LockProbeKey{
  fn drop(&mut self){
   if let Some(table)=self.table.as_ref().and_then(|owner|owner.upgrade()){
    assert!(table.shards[0].0.try_read().is_ok(),
     "owned key Drop executed while shard write lock is held");
    self.dropped.fetch_add(1,Ordering::SeqCst);
   }
  }
 }
 #[test]
 fn full_capacity_rejection_drops_key_after_unlock(){
  let table=Arc::new(ShardedTable::<LockProbeKey,usize>::new(1,1));
  let drops=Arc::new(AtomicUsize::new(0));
  let make=|id,probe|LockProbeKey{
   id,table:if probe{Some(Arc::downgrade(&table))}else{None},
   dropped:Arc::clone(&drops),
  };
  assert_eq!(table.insert(make(1,false),10),Ok(None));
  assert_eq!(table.insert(make(2,true),20),Err(TableError::Full(20)));
  assert_eq!(drops.load(Ordering::SeqCst),1);
  assert_eq!(table.len(),1);
  assert_eq!(table.remove(&make(1,false)),Some(10));
 }
 #[test]
 fn key_replacement_and_removal_drop_owned_keys_outside_shard_lock(){
  use std::sync::Arc;
  let table=Arc::new(ShardedTable::<LockProbeKey,usize>::new(1,2));
  let dropped=Arc::new(AtomicUsize::new(0));
  let mk=|id,probe|LockProbeKey{
   id,table:if probe{Some(Arc::downgrade(&table))}else{None},
   dropped:Arc::clone(&dropped),
  };
  assert!(table.insert(mk(5,true),1).is_ok());
  assert_eq!(table.insert(mk(5,true),2),Ok(Some(1)));
  assert_eq!(dropped.load(Ordering::SeqCst),1);
  assert_eq!(table.len(),1);
  let lookup=mk(5,false);
  assert_eq!(table.remove(&lookup),Some(2));
  assert_eq!(dropped.load(Ordering::SeqCst),2);
  assert_eq!(table.len(),0);
 }
 #[test]
 fn clear_drops_all_owned_keys_outside_shard_locks(){
  let table=Arc::new(ShardedTable::<LockProbeKey,usize>::new(1,16));
  let dropped=Arc::new(AtomicUsize::new(0));
  for id in 0..8{
   let key=LockProbeKey{
    id,table:Some(Arc::downgrade(&table)),
    dropped:Arc::clone(&dropped),
   };
   assert_eq!(table.insert(key,id as usize),Ok(None));
  }
  assert_eq!(table.clear(),8);
  assert_eq!(dropped.load(Ordering::SeqCst),8);
  assert_eq!(table.len(),0);
  assert_eq!(table.clear(),0);
  assert_eq!(table.insert(LockProbeKey{
   id:99,table:None,dropped:Arc::clone(&dropped),
  },99),Ok(None));
 }
 struct UntrustedValue(Arc<AtomicUsize>,bool);
 impl Drop for UntrustedValue{
  fn drop(&mut self){
   self.0.fetch_add(1,Ordering::SeqCst);
   if self.1{panic!("one native record failed during clear");}
  }
 }
 #[test]
 fn clear_continues_after_one_value_drop_panics(){
  let table=ShardedTable::new(1,4);
  let cleaned=Arc::new(AtomicUsize::new(0));
  for index in 0..3 {
   assert!(table.insert(index,UntrustedValue(
    Arc::clone(&cleaned),index==1
   )).is_ok());
  }
  assert_eq!(table.clear(),3);
  assert_eq!(cleaned.load(Ordering::SeqCst),3);
  assert_eq!(table.len(),0);
 }
 #[test]
 fn cloned_reads_do_not_borrow_shards_across_user_operations(){
  let table=ShardedTable::new(8,4);
  table.insert("key",String::from("original")).unwrap();
  let owned=table.get_cloned(&"key").unwrap();
  table.update(&"key",|current|current.unwrap().push_str("-new"));
  assert_eq!(owned,"original");
  assert_eq!(table.get_cloned(&"key").as_deref(),Some("original-new"));
  assert_eq!(table.get_cloned(&"absent"),None);
 }
 #[test]
 fn unused_capacity_reservation_is_rolled_back_during_unwind(){
  let total=AtomicUsize::new(1);
  let result=std::panic::catch_unwind(||{
   let _reservation=CapacityReservation{
    count:&total,committed:false,
   };
   panic!("simulated hash panic after capacity reservation");
  });
  assert!(result.is_err());
  assert_eq!(total.load(Ordering::Acquire),0);
 }
 #[test]
 fn bounds_and_replace(){
  let table=ShardedTable::new(4,2);
  assert_eq!(table.insert(1,10),Ok(None));
  assert_eq!(table.insert(2,20),Ok(None));
  assert_eq!(table.insert(3,30),Err(TableError::Full(30)));
  assert_eq!(table.insert(1,11),Ok(Some(10)));
  assert_eq!(table.remove(&2),Some(20));
  assert_eq!(table.len(),1);
 }
 #[test]
 #[should_panic(expected = "re-entrant ShardedTable access")]
 fn reentrant_update_inside_with_panics_instead_of_deadlocking() {
  let table = ShardedTable::new(1, 4);
  table.insert(1u64, 10u64).unwrap();
  table.with(&1u64, |_| {
   table.update(&1u64, |v| {
    if let Some(n) = v { *n += 1; }
   });
  });
 }
}
