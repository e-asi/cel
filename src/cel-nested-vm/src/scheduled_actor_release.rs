//! Bounded queued drain and explicit prepare/commit/release across VM owners.
//! Prepared or committed tickets dropped by a host deliberately stay fenced.
use super::*;
use crate::local_actor::Catalog;
use crate::async_actor::Replacement;
use crate::state_migration::Migration;
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum ReleasePhase{Draining,Prepared,Committed,Released,Aborted,Failed(Fault)}
fn gate_shards_for_workers(workers:usize)->usize{
 if workers<=1{
  1
 }else{
  cel_memory::topology::shards_for_workers(workers,2,16)
 }
}
#[repr(align(64))]
#[derive(Default)]
struct PaddedCounter(AtomicUsize);
#[inline]
fn thread_gate_hash()->usize{
 thread_local!{
  static HASH:usize={
   use std::hash::{Hash,Hasher};
   let mut h=std::collections::hash_map::DefaultHasher::new();
   std::thread::current().id().hash(&mut h);
   h.finish() as usize
  };
 }
 HASH.with(|&s|s)
}
pub(super) struct Gate{
 active:AtomicBool,
 inflight:Box<[PaddedCounter]>,
 shard_mask:usize,
 state:Mutex<Option<(u64,ReleasePhase)>>,pub(super) pause:AtomicBool,
 // Set with all execution locks held. Queued turns wait through commit and
 // resume only after the release fence opens.
 pub(super) pause_release_mailbox:AtomicBool,
 shell_migration_pending:AtomicBool,shell_migration:Mutex<std::collections::BTreeSet<u128>>,
}
impl Default for Gate{
 fn default()->Self{Self::for_workers(16)}
}
impl Gate{
 pub(super) fn for_workers(workers:usize)->Self{
  let count=gate_shards_for_workers(workers);
  let inflight=(0..count).map(|_|PaddedCounter::default()).collect::<Vec<_>>().into_boxed_slice();
  Self{
   active:AtomicBool::new(false),
   inflight,
   shard_mask:count-1,
   state:Mutex::new(None),
   pause:AtomicBool::new(false),
   pause_release_mailbox:AtomicBool::new(false),
   shell_migration_pending:AtomicBool::new(false),
   shell_migration:Mutex::new(std::collections::BTreeSet::new()),
  }
 }
}
pub(super) type AdmissionGuard<'a>=std::sync::MutexGuard<'a,Option<(u64,ReleasePhase)>>;
pub(super) struct GateTicket<'a>{
 gate:&'a Gate,
 shard:Option<usize>,
 _guard:Option<AdmissionGuard<'a>>,
}
impl Drop for GateTicket<'_>{
 #[inline]
 fn drop(&mut self){
  if let Some(shard)=self.shard{
   self.gate.inflight[shard].0.fetch_sub(1,Ordering::Release);
  }
 }
}
impl Gate{
 #[inline]
 pub(super) fn is_active(&self)->bool{self.active.load(Ordering::Relaxed)}
 #[inline]
 pub(super) fn try_fast_ticket(&self)->Option<GateTicket<'_>>{
  let shard=thread_gate_hash()&self.shard_mask;
  // Full SeqCst Dekker pair with `active.store(true, SeqCst)` in `CatalogUpgrade::queue`
  // and `inflight.load(SeqCst)` in `prepare()` so no fast-path admission can slip past.
  self.inflight[shard].0.fetch_add(1,Ordering::SeqCst);
  if !self.active.load(Ordering::SeqCst){
   return Some(GateTicket{gate:self,shard:Some(shard),_guard:None});
  }
  // Release fast-path inflight count before waiting on `self.state` so rejected
  // external traffic cannot starve `prepare()`'s `has_inflight()` drain check.
  self.inflight[shard].0.fetch_sub(1,Ordering::Release);
  None
 }
 pub(super) fn admit(&self,continuation:bool)->Result<GateTicket<'_>,Fault>{
  if let Some(ticket)=self.try_fast_ticket(){return Ok(ticket);}
  let guard=lock(&self.state);
  if guard.as_ref().is_some_and(|(_,phase)|!continuation||*phase!=ReleasePhase::Draining){
   drop(guard);
   return Err(invalid("Actor group publication is fencing new admission"));
  }
  Ok(GateTicket{gate:self,shard:None,_guard:Some(guard)})
 }
 pub(super) fn has_inflight(&self)->bool{
  self.inflight.iter().any(|c|c.0.load(Ordering::SeqCst)!=0)
 }
 pub(super) fn set_shell_migration(&self,types:std::collections::BTreeSet<u128>){
  let active=!types.is_empty();*lock(&self.shell_migration)=types;
  self.shell_migration_pending.store(active,Ordering::Release);
 }
 pub(super) fn pauses_shell_type(&self,actor_type:u128)->bool{
  self.shell_migration_pending.load(Ordering::Acquire)&&lock(&self.shell_migration).contains(&actor_type)
 }
}
pub struct CatalogUpdate{pub service:Service,pub expected:Arc<Catalog>,pub next:Arc<Catalog>}
struct PreparedGroup{actors:Vec<Arc<ScheduledActor>>,states:Vec<Replacement>,revisions:Vec<u64>,waits:Vec<Option<(WaitTicket,AwaitTicket)>>,children:Vec<(u64,Arc<Plan>)>}
fn settled(state:&State,online:bool,carry_mailbox:bool)->bool{
 if state.closed||state.stopping||!state.ready{return false;}
 if let Some(slot)=&state.wait{return online&&state.core.parked_control()&&slot.is_parkable_control_wait();}
 state.direct_receive.is_none()&&state.effect.is_none()&&state.core.at_handler_boundary()&&(carry_mailbox||state.core.pending()==0)
}
#[must_use="poll the drain, then commit/release or explicitly abort"]
pub struct CatalogUpgrade{id:u64,targets:Vec<CatalogUpdate>,migrations:Vec<BTreeMap<u128,Migration>>,deadline:Instant,phase:ReleasePhase,prepared:Vec<PreparedGroup>,members:Vec<(u64,Vec<u64>)>,result:Vec<(u64,u64)>}
impl Service{
 pub fn queue_catalog_upgrade(&self,expected:Arc<Catalog>,next:Arc<Catalog>,timeout:Duration)->Result<CatalogUpgrade,Fault>{
  CatalogUpgrade::queue(vec![CatalogUpdate{service:self.clone(),expected,next}],timeout)
 }
 pub fn publication_phase(&self)->Option<(u64,ReleasePhase)>{lock(&self.owner.gate.state).clone()}
}
impl CatalogUpgrade{
 pub fn queue(mut targets:Vec<CatalogUpdate>,timeout:Duration)->Result<Self,Fault>{
  if targets.is_empty()||timeout<Duration::from_millis(1){return Err(invalid("publication needs at least 1 VM group and a positive drain deadline"));}
  targets.sort_by_key(|target|target.service.owner.domain);
  if targets.windows(2).any(|pair|pair[0].service.owner.domain==pair[1].service.owner.domain){return Err(invalid("duplicate VM publication target"));}
  let migrations=targets.iter().map(|target|target.expected.prepare_publication(&target.next)).collect::<Result<Vec<_>,_>>()?;
  let id=fresh_publication_id()?;
  let mut gates=targets.iter().map(|target|lock(&target.service.owner.gate.state)).collect::<Vec<_>>();
  if gates.iter().any(|gate|gate.is_some()){return Err(invalid("a VM publication is already queued"));}
  for target in &targets{if target.service.owner.read_actors().closed{return Err(Fault::Cancelled);}}
  for(gate,target)in gates.iter_mut().zip(&targets){target.service.owner.gate.active.store(true,Ordering::SeqCst);**gate=Some((id,ReleasePhase::Draining));target.service.owner.gate.pause.store(target.service.owner.config.service.is_some(),Ordering::Release);}drop(gates);
  Ok(Self{id,targets,migrations,deadline:Instant::now()+timeout,phase:ReleasePhase::Draining,prepared:vec![],members:vec![],result:vec![]})
 }
 pub fn id(&self)->u64{self.id}
 pub fn phase(&self)->ReleasePhase{self.phase.clone()}
 pub fn revisions(&self)->&[(u64,u64)]{&self.result}
 pub fn revisions_for(&self,service:&Service)->Vec<(u64,u64)>{
  let Some((_,members))=self.members.iter().find(|(domain,_)|*domain==service.owner.domain)else{return vec![]};
  self.result.iter().filter(|(id,_)|members.contains(id)).copied().collect()
 }
 pub fn poll_prepare(&mut self)->ReleasePhase{
  if self.phase!=ReleasePhase::Draining{return self.phase();}
  if Instant::now()>=self.deadline{self.fail(Fault::DeadlineExceeded);return self.phase();}
  // Maintenance may finish old supervision work. No new external requests
  // enter, but causal local work remains admitted throughout the drain.
  for target in &self.targets{target.service.maintain();}
  match self.prepare(true){Ok(Some(prepared))=>{self.prepared=prepared;self.phase=ReleasePhase::Prepared;},Ok(None)=>{},Err(fault)=>self.fail(fault)}
  self.phase()
 }
 /// Probe quiescence without closing causal admission. A coordinator waits
 /// for every participant to drain before asking any participant to prepare.
 pub fn poll_drained(&mut self)->Result<bool,Fault>{
  if self.phase!=ReleasePhase::Draining{return Ok(matches!(self.phase,ReleasePhase::Prepared|ReleasePhase::Committed|ReleasePhase::Released));}
  if Instant::now()>=self.deadline{self.fail(Fault::DeadlineExceeded);return Err(Fault::DeadlineExceeded);}
  for target in &self.targets{target.service.maintain();}
  match self.prepare(false){Ok(prepared)=>Ok(prepared.is_some()),Err(fault)=>{self.fail(fault.clone());Err(fault)}}
 }
 fn prepare(&self,freeze:bool)->Result<Option<Vec<PreparedGroup>>,Fault>{
  // W4-06d: pre-index target plans off-lock so the global upgrade barrier
  // performs O(1) lookups per actor instead of O(actors * plans) scans.
  let plan_maps:Vec<std::collections::HashMap<u128,Arc<Plan>>>=if freeze{
   self.targets.iter().map(|target|{
    target.next.plans().values().map(|plan|(plan.contract().actor_type_id,Arc::clone(plan))).collect()
   }).collect()
  }else{Vec::new()};
  let mut gates=self.targets.iter().map(|target|lock(&target.service.owner.gate.state)).collect::<Vec<_>>();
  if gates.iter().any(|gate|gate.as_ref()!=Some(&(self.id,ReleasePhase::Draining))){return Err(invalid("publication drain fence changed"));}
  if self.targets.iter().any(|target|target.service.owner.gate.has_inflight()){return Ok(None);}
  let owners_actors=self.targets.iter().map(|target|target.service.owner.read_actors()).collect::<Vec<_>>();
  let owners_life=self.targets.iter().map(|target|target.service.owner.read_life()).collect::<Vec<_>>();
  if owners_actors.iter().any(|owner|owner.closed){return Err(Fault::Cancelled);}
  if owners_life.iter().any(|life|life.pending()!=0)||self.targets.iter().any(|target|target.service.owner.lifecycle_reports.load(Ordering::Acquire)!=0){return Ok(None);}
  if self.targets.iter().any(|target|target.service.io_stats().is_some_and(|stats|if target.service.owner.config.service.is_some(){stats.business_inflight!=0}else{stats.inflight!=0})){return Ok(None);}
  let local=self.targets.iter().map(|target|lock(&target.service.owner.local).as_ref().map(|driver|driver.handle()).ok_or_else(||invalid("publication local driver is absent"))).collect::<Result<Vec<_>,_>>()?;
  if local.iter().zip(&self.targets).any(|(local,target)|if target.service.owner.config.service.is_some(){!local.publication_idle()}else{!local.quiescent()}){return Ok(None);}
  let actors=self.targets.iter().map(|target|target.service.owner.directory.snapshot_entries_sorted().into_iter().map(|(_,a)|a).collect::<Vec<_>>()).collect::<Vec<_>>();
  // Publication holds the admission/owner locks. Do not wait on an Actor
  // which may itself be trying to admit a descendant under those locks.
  let mut guards=Vec::with_capacity(actors.len());
  for group in &actors{
   let mut states=Vec::with_capacity(group.len());
   for actor in group{
    let state=match actor.state.try_lock(){
     Ok(state)=>state,
     Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
     Err(std::sync::TryLockError::WouldBlock)=>return Ok(None),
    };
    states.push(state);
   }
   guards.push(states);
  }
  if guards.iter().flatten().any(|state|state.closed||state.stopping){return Err(Fault::Cancelled);}
  for ((states,group),migrations) in guards.iter_mut().zip(&actors).zip(&self.migrations){
   for (state,actor) in states.iter_mut().zip(group){
    if !unsafe{actor.direct_inbox.is_empty_consumer()}{
     if migrations.is_empty(){return Ok(None);}
     if !actor.fold_directs_if_ready(state){return Ok(None);}
    }
    if !unsafe{actor.direct_inbox.is_empty_consumer()}{return Ok(None);}
    state.core.flush_hot_state();
   }
  }
  if guards.iter().zip(&self.targets).zip(&self.migrations).any(|((states,target),migrations)|
   states.iter().any(|state|!settled(state,target.service.owner.config.service.is_some(),!migrations.is_empty()))){return Ok(None);}
  let catalogs=local.iter().map(|local|local.catalog_lock()).collect::<Vec<_>>();
  if catalogs.iter().zip(&self.targets).any(|(current,target)|!Arc::ptr_eq(current,&target.expected)){return Err(invalid("queued publication catalog is stale"));}
  let children=owners_life.iter().zip(&self.targets).map(|(life,target)|life.upgraded_children(&target.next)).collect::<Result<Vec<_>,_>>();
  let Ok(children)=children else{return Ok(None);};
  if !freeze{return Ok(Some(vec![]));} // A drain probe does not execute migration callbacks.
  let mut prepared=vec![];let mut bytes=0usize;
  for(((((target,actors),guards),migrations),children),plan_map)in self.targets.iter().zip(&actors).zip(&guards).zip(&self.migrations).zip(children).zip(&plan_maps){
   let mut states=vec![];let mut revisions=vec![];
   let mut budget=crate::eval::Options{max_depth:target.service.owner.config.frame.max_depth,
    max_memory_bytes:target.service.owner.config.frame.max_memory_bytes,max_output_bytes:0,deadline:Some(self.deadline),..Default::default()};
   for(actor,state)in actors.iter().zip(guards){
    let plan=plan_map.get(&actor.actor_type).ok_or_else(||invalid("queued catalog lacks a member type"))?;
    let replacement=if state.wait.as_ref().is_some_and(|slot|slot.is_parkable_control_wait())&&state.core.parked_control(){
     if migrations.contains_key(&actor.actor_type){return Err(invalid("code_change requires the control Handler to finish"));}
     state.core.prepare_parked_replacement(Arc::clone(plan),target.next.image())
    }else{
     let migration=migrations.get(&actor.actor_type).map(|migration|(migration,&mut budget));
     state.core.prepare_replacement(Arc::clone(plan),target.next.image(),!migrations.is_empty(),migration)
    };
    if Instant::now()>=self.deadline{return Err(Fault::DeadlineExceeded);}
    let replacement=replacement?;
    bytes=bytes.checked_add(replacement.bytes).ok_or(Fault::MemoryExceeded)?;
    revisions.push(state.core.snapshot().0);states.push(replacement);
   }
   let waits=guards.iter().map(|state|state.wait.as_ref().map(|slot|(slot.ticket,slot.await_ticket))).collect();
   prepared.push(PreparedGroup{actors:actors.clone(),states,revisions,waits,children});
  }
  if Instant::now()>=self.deadline{return Err(Fault::DeadlineExceeded);}
  for ((gate,target),migrations) in gates.iter_mut().zip(&self.targets).zip(&self.migrations){
   target.service.owner.gate.pause_release_mailbox.store(!migrations.is_empty(),Ordering::Release);
   **gate=Some((self.id,ReleasePhase::Prepared));
  }
  Ok(Some(prepared))
 }
 /// Idempotent after success. New admission remains fenced until release().
 pub fn commit(&mut self)->Result<(),Fault>{
  if matches!(self.phase,ReleasePhase::Committed|ReleasePhase::Released){return Ok(());}
  if self.phase!=ReleasePhase::Prepared{return Err(invalid("publication is not prepared"));}
  let mut gates=self.targets.iter().map(|target|lock(&target.service.owner.gate.state)).collect::<Vec<_>>();
  if gates.iter().any(|gate|gate.as_ref()!=Some(&(self.id,ReleasePhase::Prepared))){return Err(invalid("prepared publication fence changed"));}
  let owners_actors=self.targets.iter().map(|target|target.service.owner.write_actors()).collect::<Vec<_>>();
  let mut owners_life=self.targets.iter().map(|target|target.service.owner.write_life()).collect::<Vec<_>>();
  let actors=self.prepared.iter().map(|group|group.actors.clone()).collect::<Vec<_>>();
  let mut guards=Vec::with_capacity(actors.len());
  for group in &actors{
   let mut states=Vec::with_capacity(group.len());
   for actor in group{
    let state=match actor.state.try_lock(){
     Ok(state)=>state,
     Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
     Err(std::sync::TryLockError::WouldBlock)=>return Err(invalid("prepared Actor execution lock busy; retry commit")),
    };
    if !unsafe{actor.direct_inbox.is_empty_consumer()}{return Err(invalid("prepared Actor has new direct messages"));}
    states.push(state);
   }
   guards.push(states);
  }
  let local=self.targets.iter().map(|target|lock(&target.service.owner.local).as_ref().map(|driver|driver.handle()).ok_or_else(||invalid("publication driver disappeared"))).collect::<Result<Vec<_>,_>>()?;
  let mut catalogs=local.iter().map(|local|local.catalog_lock()).collect::<Vec<_>>();
  for(index,((owner,group),target))in owners_actors.iter().zip(&self.prepared).zip(&self.targets).enumerate(){
   let online=target.service.owner.config.service.is_some();
   if owner.closed||owners_life[index].pending()!=0||target.service.io_stats().is_some_and(|stats|if online{stats.business_inflight!=0}else{stats.inflight!=0})||(target.service.owner.directory.len()!=group.actors.len()||group.actors.iter().any(|actor|!target.service.owner.directory.get(actor.id).is_some_and(|cur|Arc::ptr_eq(&cur,actor))))||if online{!local[index].publication_idle()}else{!local[index].quiescent()}||!Arc::ptr_eq(&catalogs[index],&target.expected){return Err(invalid("prepared VM membership/catalog changed"));}
   for((state,revision),waiting)in guards[index].iter().zip(&group.revisions).zip(&group.waits){if !settled(state,online,!self.migrations[index].is_empty())||state.wait.as_ref().map(|slot|(slot.ticket,slot.await_ticket))!=*waiting||state.core.snapshot().0!=*revision{return Err(invalid("prepared Actor changed"));}}
  }
  let mut pins=self.targets.iter().zip(&guards).map(|(target,states)|{
   let updates=states.iter().filter_map(|state|state.wait.as_ref().map(|slot|(slot.ticket,Arc::clone(&slot.image),target.next.image()))).collect();
   target.service.owner.waits.prepare_image_rebind(updates).map_err(|e|invalid(format!("control wait changed: {e:?}")))
  }).collect::<Result<Vec<_>,_>>()?;
  for pin in &mut pins{pin.apply();}
  let mut retired=vec![];let mut children_retired=vec![];let mut revisions=vec![];
  for(index,group)in self.prepared.iter_mut().enumerate(){
   for((state,actor),replacement)in guards[index].iter_mut().zip(&group.actors).zip(std::mem::take(&mut group.states)){
    revisions.push((actor.id,replacement.revision));if let Some(slot)=&mut state.wait{slot.image=self.targets[index].next.image();}retired.push(state.core.swap_replacement(replacement));
   }
   children_retired.extend(owners_life[index].install_children(std::mem::take(&mut group.children),self.targets[index].next.image()));
   local[index].refresh_direct_routes(&self.targets[index].next);
   *catalogs[index]=Arc::clone(&self.targets[index].next);
   *gates[index]=Some((self.id,ReleasePhase::Committed));
  }
  drop(pins);drop(catalogs);drop(guards);drop(owners_life);drop(owners_actors);drop(gates);drop(retired);drop(children_retired);
  for target in &mut self.targets{target.expected=Arc::clone(&target.next);}
  self.members=self.targets.iter().zip(&self.prepared).map(|(target,group)|(target.service.owner.domain,group.actors.iter().map(|actor|actor.id).collect())).collect();
  self.result=revisions;self.phase=ReleasePhase::Committed;Ok(())
 }
 pub fn release(&mut self)->Result<(),Fault>{
  if self.phase==ReleasePhase::Released{return Ok(());}
  if self.phase!=ReleasePhase::Committed{return Err(invalid("only a committed publication can release admission"));}
  self.clear_gates();self.prepared.clear();self.targets.clear();self.migrations.clear();self.phase=ReleasePhase::Released;Ok(())
 }
 pub fn abort(&mut self)->Result<(),Fault>{
  if self.phase==ReleasePhase::Aborted{return Ok(());}
  if matches!(self.phase,ReleasePhase::Committed|ReleasePhase::Released){return Err(invalid("a committed publication cannot abort"));}
  self.clear_gates();self.prepared.clear();self.targets.clear();self.migrations.clear();self.phase=ReleasePhase::Aborted;Ok(())
 }
 /// Convenience local queue: drain, commit and reopen in one polled step.
 pub fn poll(&mut self)->ReleasePhase{
  if self.poll_prepare()==ReleasePhase::Prepared{if let Err(fault)=self.commit(){self.fail(fault);}else{let _=self.release();}}
  self.phase()
 }
 fn clear_gates(&self){
  let mut gates=self.targets.iter().map(|target|lock(&target.service.owner.gate.state)).collect::<Vec<_>>();
  for(gate,target)in gates.iter_mut().zip(&self.targets){if gate.as_ref().is_some_and(|(id,_)|*id==self.id){
   **gate=None;target.service.owner.gate.pause.store(false,Ordering::Release);
   target.service.owner.gate.pause_release_mailbox.store(false,Ordering::Release);
   target.service.owner.gate.active.store(false,Ordering::Release);
  }}drop(gates);
  for target in &self.targets{let actors=target.service.owner.directory.snapshot_values();for actor in actors{let mut state=lock(&actor.state);if state.core.pending()>0||!unsafe{actor.direct_inbox.is_empty_consumer()}{actor.schedule(&mut state);}}}
 }
 fn fail(&mut self,fault:Fault){self.clear_gates();self.prepared.clear();self.targets.clear();self.migrations.clear();self.phase=ReleasePhase::Failed(fault);}
}
impl Drop for CatalogUpgrade{fn drop(&mut self){if self.phase==ReleasePhase::Draining{self.clear_gates();}}}
#[cfg(test)]
#[path="scheduled_actor_release_tests.rs"] mod tests;

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn gate_tracks_fast_path_inflight_admissions() {
        let gate = Gate::default();
        assert!(!gate.has_inflight());
        let ticket = gate.admit(false).expect("fast path admit");
        assert!(gate.has_inflight());
        drop(ticket);
        assert!(!gate.has_inflight());
    }
}
