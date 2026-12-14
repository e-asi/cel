//! Bounded Actor-native async admission and non-reusable instance IDs.
//! Quota counts waiting mailbox snapshots AND running continuations.
//! The permit is owned by the pending route until spawn, then by the
//! native AsyncHost callback's lifetime (NOT by a droppable result RX).
use std::collections::HashMap;
use std::sync::{Arc,Mutex,MutexGuard};
use cel_runtime::ActorId;
use cel_counter::CounterJournal;

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|e|e.into_inner())
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum AdmissionError{
 InvalidLimit,
 GlobalFull,
 ActorFull,
 InstanceExhausted,
 DurableJournal,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub struct AdmissionStats{
 pub active:usize,
 pub actors:usize,
 pub next_instance:u64,
 pub max_global:usize,
 pub max_per_actor:usize,
}
struct State{
 next_instance:u64,
 /// The highest instance reserved on stable storage before use.
 /// A crash skips any allocated-but-unused IDs from the last block.
 reserved_through:u64,
 max_global:usize,
 max_per_actor:usize,
 active:usize,
 per_actor:HashMap<ActorId,usize>,
}
/// One allocator per ReleaseManager. IDs increase monotonically over
/// ALL Actor incarnations and all CodeImage releases in this process.
/// Never wrap/recycle an instance ID, including after cancellation.
#[derive(Clone)]
pub struct AsyncAdmission{
 inner:Arc<Mutex<State>>,
 journal:Arc<Mutex<Option<CounterJournal>>>,
}
pub struct AsyncPermit{
 inner:Arc<Mutex<State>>,
 actor:ActorId,
 instance:u32,
}
impl AsyncPermit{
 pub fn instance(&self)->u32{self.instance}
}
impl Drop for AsyncPermit{
 fn drop(&mut self){
  let mut state=lock(&self.inner);
  // Only one owner of each permit exists and the allocation is atomic.
  // Clearing the last Actor entry prevents unbounded map tombstones.
  if let Some(used)=state.per_actor.get_mut(&self.actor){
   *used-=1;
   if *used==0{state.per_actor.remove(&self.actor);}
   state.active-=1;
  }
 }
}
impl AsyncAdmission{
 pub fn new(max_global:usize,max_per_actor:usize)
 ->Result<Self,AdmissionError>{
  if max_global==0||max_per_actor==0{return Err(AdmissionError::InvalidLimit);}
  Ok(Self{
   inner:Arc::new(Mutex::new(State{
    next_instance:1,reserved_through:u32::MAX as u64,
    max_global,max_per_actor,active:0,
    per_actor:HashMap::new(),
   })),
   journal:Arc::new(Mutex::new(None)),
  })
 }
 /// A crash-recovered allocator backed by the SAME private, exclusive
 /// CounterJournal semantics as release activation. It persistently
 /// reserves blocks of 65536 IDs before issuing the first ID of a block;
 /// an unclean restart skips the remainder of any reserved block.
 ///
 /// The journal must be opened only by one ReleaseManager process.
 /// Copying/rolling back a whole filesystem snapshot still requires
 /// external epoch fencing; the journal is not a hardware root of trust.
 pub fn durable(
  journal:CounterJournal,max_global:usize,max_per_actor:usize
 )->Result<Self,AdmissionError>{
  if max_global==0||max_per_actor==0{return Err(AdmissionError::InvalidLimit);}
  let previous=journal.highest();
  let next=previous.checked_add(1)
   .ok_or(AdmissionError::InstanceExhausted)?;
  Ok(Self{
   inner:Arc::new(Mutex::new(State{
    next_instance:next,reserved_through:previous,
    max_global,max_per_actor,active:0,
    per_actor:HashMap::new(),
   })),
   journal:Arc::new(Mutex::new(Some(journal))),
  })
 }
 /// Decreasing a limit does not invalidate already-running work.
 /// New reservations fail while use exceeds the new limit.
 pub fn set_limits(
  &self,max_global:usize,max_per_actor:usize
 )->Result<(),AdmissionError>{
  if max_global==0||max_per_actor==0{return Err(AdmissionError::InvalidLimit);}
  let mut state=lock(&self.inner);
  state.max_global=max_global;
  state.max_per_actor=max_per_actor;
  Ok(())
 }
 pub fn stats(&self)->AdmissionStats{
  let state=lock(&self.inner);
  AdmissionStats{
   active:state.active,actors:state.per_actor.len(),
   next_instance:state.next_instance,
   max_global:state.max_global,max_per_actor:state.max_per_actor,
  }
 }
 pub fn reserve(&self,actor:ActorId)->Result<AsyncPermit,AdmissionError>{
  loop{
   let needed_watermark={
    let mut state=lock(&self.inner);
    if state.active>=state.max_global{return Err(AdmissionError::GlobalFull);}
    if state.per_actor.get(&actor).copied().unwrap_or(0)>=state.max_per_actor{
     return Err(AdmissionError::ActorFull);
    }
    let instance=u32::try_from(state.next_instance)
     .map_err(|_|AdmissionError::InstanceExhausted)?;
    if instance==0{return Err(AdmissionError::InstanceExhausted);}
    if state.next_instance<=state.reserved_through{
     state.next_instance+=1; // never wraps or recycles a u32 identity
     state.active+=1;
     *state.per_actor.entry(actor).or_insert(0)+=1;
     return Ok(AsyncPermit{
      inner:Arc::clone(&self.inner),actor,instance
     });
    }
    state.next_instance.saturating_add(65535).min(u32::MAX as u64)
   };
   // Persist the upper limit OUTSIDE self.inner so permit drops and
   // concurrent readers never block on fsync.
   let journal_guard=lock(&self.journal);
   let Some(journal)=journal_guard.as_ref() else{
    return Err(AdmissionError::DurableJournal);
   };
   let observed_highest=match journal.advance(needed_watermark){
    Ok(())=>needed_watermark,
    Err(cel_counter::Error::Rollback)=>journal.highest(),
    Err(_)=>return Err(AdmissionError::DurableJournal),
   };
   drop(journal_guard);
   let mut state=lock(&self.inner);
   if observed_highest>state.reserved_through{
    state.reserved_through=observed_highest;
   }
  }
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::collections::HashSet;
 use std::thread;
 #[test]
 fn actor_quota_includes_pending_routes_and_releases_on_drop(){
  let pool=AsyncAdmission::new(3,2).unwrap();
  let a=ActorId{slot:1,generation:2};
  let b=ActorId{slot:2,generation:2};
  let p1=pool.reserve(a).unwrap();
  let p2=pool.reserve(a).unwrap();
  assert_eq!(pool.reserve(a).err(),Some(AdmissionError::ActorFull));
  let p3=pool.reserve(b).unwrap();
  assert_eq!(pool.reserve(b).err(),Some(AdmissionError::GlobalFull));
  assert_eq!(pool.stats().active,3);
  let used=[p1.instance(),p2.instance(),p3.instance()];
  drop(p2);
  let p4=pool.reserve(a).unwrap();
  assert!(!used.contains(&p4.instance()));
  drop((p1,p3,p4));
  assert_eq!(pool.stats().active,0);
  assert_eq!(pool.stats().actors,0);
 }
 #[test]
 fn no_instance_reuse_across_release_or_actor_generation(){
  let pool=AsyncAdmission::new(2,1).unwrap();
  let a=ActorId{slot:11,generation:1};
  let first=pool.reserve(a).unwrap().instance();
  let second=pool.reserve(ActorId{slot:11,generation:2}).unwrap().instance();
  assert_ne!(first,second);
  assert_eq!(pool.stats().next_instance,3);
 }
 #[test]
 fn concurrent_reservations_never_exceed_global_limit_or_duplicate_id(){
  let pool=AsyncAdmission::new(128,64).unwrap();
  let mut jobs=Vec::new();
  for i in 0..16{
   let pool=pool.clone();
   jobs.push(thread::spawn(move ||{
    let actor=ActorId{slot:i,generation:1};
    (0..8).map(|_|pool.reserve(actor).unwrap()).collect::<Vec<_>>()
   }));
  }
  let all=jobs.into_iter().flat_map(|h|h.join().unwrap())
   .collect::<Vec<_>>();
  assert_eq!(pool.stats().active,128);
  let ids=all.iter().map(|p|p.instance()).collect::<HashSet<_>>();
  assert_eq!(ids.len(),128);
  drop(all);
  assert_eq!(pool.stats().active,0);
 }
 #[test]
 fn durable_ids_skip_crash_reserved_ranges_across_reopen(){
  use std::time::{SystemTime,UNIX_EPOCH};
  let nonce=SystemTime::now().duration_since(UNIX_EPOCH)
   .unwrap().as_nanos();
  let path=std::env::temp_dir().join(format!(
   "cel-async-quota-{}-{nonce}.counterlog",std::process::id()
  ));
  let actor=ActorId{slot:5,generation:1};
  let first={
   let journal=CounterJournal::open(&path).unwrap();
   let pool=AsyncAdmission::durable(journal,2,2).unwrap();
   let held=pool.reserve(actor).unwrap();
   assert_eq!(pool.stats().next_instance,2);
   held.instance()
  };
  let journal=CounterJournal::open(&path).unwrap();
  let pool=AsyncAdmission::durable(journal,2,2).unwrap();
  let second=pool.reserve(actor).unwrap().instance();
  assert!(second>first+1,
   "crash-recovered instance must skip already-persisted block");
  drop(pool); // close journal handle before deletion on Windows
  std::fs::remove_file(path).unwrap();
 }
 #[test]
 fn changed_limits_only_affect_future_reservations(){
  let pool=AsyncAdmission::new(3,3).unwrap();
  let actor=ActorId{slot:5,generation:1};
  let first=pool.reserve(actor).unwrap();
  let second=pool.reserve(actor).unwrap();
  pool.set_limits(1,1).unwrap();
  assert_eq!(pool.reserve(actor).err(),Some(AdmissionError::GlobalFull));
  drop((first,second));
  assert!(pool.reserve(actor).is_ok());
 }

 #[test]
 fn durable_concurrent_reservations_retry_on_rollback_without_spurious_failure(){
  let dir=std::env::temp_dir().join(format!(
   "cel-async-admission-concurrent-{}-{}",
   std::process::id(),
   std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
  ));
  std::fs::create_dir_all(&dir).unwrap();
  let journal=CounterJournal::open(&dir.join("instances.counterlog")).unwrap();
  let pool=AsyncAdmission::durable(journal,4096,4096).unwrap();
  // Advance across multiple 65536-ID journal blocks under 8-thread contention.
  let threads=8usize;
  let per_thread=20_000usize;
  let mut handles=Vec::with_capacity(threads);
  for t in 0..threads{
   let pool=pool.clone();
   handles.push(thread::spawn(move||{
    let actor=ActorId{slot:(t+1) as u64,generation:1};
    let mut ids=Vec::with_capacity(per_thread);
    for _ in 0..per_thread{
     let permit=pool.reserve(actor).expect("durable concurrent reserve must never fail");
     ids.push(permit.instance());
    }
    ids
   }));
  }
  let mut all=HashSet::with_capacity(threads*per_thread);
  for handle in handles{
   for id in handle.join().unwrap(){
    assert!(all.insert(id),"duplicate instance id {id}");
   }
  }
  assert_eq!(all.len(),threads*per_thread);
  assert_eq!(pool.stats().active,0);
  let _=std::fs::remove_dir_all(&dir);
 }
}
