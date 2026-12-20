//! Bounded process-local monitors, links and ordered group supervision.
//! Owner -> Actor is the only lock order; workers publish exit snapshots and
//! never call back into the owner while holding their execution mutex.
use super::*;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
#[path="actor_startup.rs"]
mod startup;
#[cfg(test)]
#[path="remote_link_policy_tests.rs"] mod remote_link_policy_tests;
use startup::{Backoff,StartupSpec,StartRun,RestartBatch,Phase};

#[inline]
fn name_hash(name: &str) -> usize {
 let mut h: u64 = 0xcbf29ce484222325;
 for &b in name.as_bytes() {
  h ^= u64::from(b);
  h = h.wrapping_mul(0x100000001b3);
 }
 h as usize
}

/// Sharded ordered name registry with per-Actor reverse index.
/// Preserves exact global lexicographical pagination via k-way shard merge while
/// eliminating global `Lifecycle` lock contention on `whereis`/`register` and
/// O(N) `names.retain` scans on Actor exit.
type NameShard = CachePadded<std::sync::RwLock<BTreeMap<Arc<str>, (u64, u128)>>>;
type ActorNamesShard = CachePadded<Mutex<HashMap<u64, Vec<Arc<str>>>>>;

pub(super) struct NameRegistry {
 shards: Box<[NameShard]>,
 by_actor: Box<[ActorNamesShard]>,
 shard_mask: usize,
 count: AtomicUsize,
}

impl Default for NameRegistry {
 fn default() -> Self {
  let count = adaptive_shards();
  let shards = (0..count)
   .map(|_| CachePadded(std::sync::RwLock::new(BTreeMap::new())))
   .collect::<Vec<_>>()
   .into_boxed_slice();
  let by_actor = (0..count)
   .map(|_| CachePadded(Mutex::new(HashMap::new())))
   .collect::<Vec<_>>()
   .into_boxed_slice();
  Self {
   shards,
   by_actor,
   shard_mask: count - 1,
   count: AtomicUsize::new(0),
  }
 }
}

impl NameRegistry {
 #[inline]
 pub(super) fn len(&self) -> usize {
  self.count.load(Ordering::Relaxed)
 }

 pub(super) fn clear(&self) {
  for shard in self.shards.iter() {
   shard.write().unwrap_or_else(|e| e.into_inner()).clear();
  }
  for shard in self.by_actor.iter() {
   lock(shard).clear();
  }
  self.count.store(0, Ordering::Relaxed);
 }

 pub(super) fn get(&self, name: &str) -> Option<(u64, u128)> {
  let shard = self.shards[name_hash(name) & self.shard_mask].read().unwrap_or_else(|e| e.into_inner());
  shard.get(name).copied()
 }

 pub(super) fn insert(&self, name: &str, target: u64, actor_type: u128) -> bool {
  let mut shard = self.shards[name_hash(name) & self.shard_mask].write().unwrap_or_else(|e| e.into_inner());
  if shard.contains_key(name) {
   return false;
  }
  let key: Arc<str> = Arc::from(name);
  shard.insert(Arc::clone(&key), (target, actor_type));
  lock(&self.by_actor[(target as usize) & self.shard_mask])
   .entry(target)
   .or_default()
   .push(key);
  self.count.fetch_add(1, Ordering::Relaxed);
  true
 }

 pub(super) fn remove(&self, name: &str, target: u64, actor_type: u128) -> bool {
  let mut shard = self.shards[name_hash(name) & self.shard_mask].write().unwrap_or_else(|e| e.into_inner());
  if shard.get(name) != Some(&(target, actor_type)) {
   return false;
  }
  shard.remove(name);
  let mut actor_shard = lock(&self.by_actor[(target as usize) & self.shard_mask]);
  if let Some(names) = actor_shard.get_mut(&target) {
   names.retain(|n| n.as_ref() != name);
   if names.is_empty() {
    actor_shard.remove(&target);
   }
  }
  self.count.fetch_sub(1, Ordering::Relaxed);
  true
 }

 /// Remove all names registered to `actor_id` in O(deg) time.
 pub(super) fn retire_actor(&self, actor_id: u64) {
  let names = lock(&self.by_actor[(actor_id as usize) & self.shard_mask]).remove(&actor_id);
  let Some(names) = names else { return; };
  for name in names {
   let mut shard = self.shards[name_hash(&name) & self.shard_mask].write().unwrap_or_else(|e| e.into_inner());
   if shard.get(name.as_ref()).is_some_and(|&(id, _)| id == actor_id) {
    shard.remove(name.as_ref());
    self.count.fetch_sub(1, Ordering::Relaxed);
   }
  }
 }

 pub(super) fn observer_registered_names(&self, after: Option<&str>, limit: usize) -> Vec<(String, u64, u128)> {
  use std::ops::Bound::{Excluded, Unbounded};
  if limit == 0 || self.len() == 0 {
   return Vec::new();
  }
  let mut merged = Vec::new();
  for shard_lock in self.shards.iter() {
   let shard = shard_lock.read().unwrap_or_else(|e| e.into_inner());
   if shard.is_empty() {
    continue;
   }
   let iter = match after {
    Some(s) => shard.range::<str, _>((Excluded(s), Unbounded)),
    None => shard.range::<str, _>((Unbounded, Unbounded)),
   };
   for (name, &(actor, kind)) in iter.take(limit) {
    merged.push((name.to_string(), actor, kind));
   }
  }
  merged.sort_unstable_by(|a, b| a.0.cmp(&b.0));
  merged.truncate(limit);
  merged
 }

 pub(super) fn observer_names_for_actors(&self, ids: &[u64]) -> HashMap<u64, String> {
  let mut out = HashMap::new();
  if self.len() == 0 || ids.is_empty() {
   return out;
  }
  for &id in ids {
   let shard = lock(&self.by_actor[(id as usize) & self.shard_mask]);
   if let Some(names) = shard.get(&id) {
    if let Some(min_name) = names.iter().min() {
     out.insert(id, min_name.to_string());
    }
   }
  }
  out
 }

 pub(super) fn observer_names_for_actor(&self, id: u64, limit: usize) -> Vec<String> {
  if self.len() == 0 || limit == 0 {
   return Vec::new();
  }
  let shard = lock(&self.by_actor[(id as usize) & self.shard_mask]);
  let Some(names) = shard.get(&id) else {
   return Vec::new();
  };
  let mut out: Vec<String> = names.iter().map(|n| n.to_string()).collect();
  out.sort_unstable();
  out.truncate(limit);
  out
 }
}

#[derive(Clone,Debug,PartialEq,Eq)]
pub enum ExitReason{Normal,Stopped,Failed(String),Shutdown,NoProcess}
impl ExitReason{
 pub fn failed(reason:impl AsRef<str>)->Self{Self::Failed(reason.as_ref().chars().take(512).collect())}
 pub fn abnormal(&self)->bool{matches!(self,Self::Failed(_)|Self::NoProcess)}
 pub(crate) fn value(&self)->Value{
  let (tag,payload)=match self{Self::Normal=>(0,None),Self::Stopped=>(1,None),Self::Failed(reason)=>(2,Some(Box::new(Value::Text(reason.clone())))),Self::Shutdown=>(3,None),Self::NoProcess=>(4,None)};
  Value::Variant{tag,payload}
 }
}
pub(super) fn is_execution_failure(fault:&Fault)->bool{
 !matches!(fault,Fault::Cancelled|Fault::DeadlineExceeded|Fault::DepthExceeded|Fault::MemoryExceeded|Fault::OutputExceeded)
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RestartPolicy{Permanent,Transient,Temporary}
impl RestartPolicy{
 pub(crate) fn parse(policy:&str)->Result<Self,Fault>{match policy{
  "permanent"=>Ok(Self::Permanent),"transient"=>Ok(Self::Transient),"temporary"=>Ok(Self::Temporary),_=>Err(invalid("restart policy must be permanent, transient or temporary")),
 }}
 fn restarts(self,reason:&ExitReason)->bool{!matches!(reason,ExitReason::Shutdown)&&match self{Self::Permanent=>true,Self::Transient=>reason.abnormal(),Self::Temporary=>false}}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RestartStrategy{OneForOne,OneForAll,RestForOne}
impl RestartStrategy{
 pub(crate) fn parse(strategy:&str)->Result<Self,Fault>{match strategy{
  "one_for_one"=>Ok(Self::OneForOne),"one_for_all"=>Ok(Self::OneForAll),"rest_for_one"=>Ok(Self::RestForOne),
  _=>Err(invalid("supervision strategy must be one_for_one, one_for_all or rest_for_one")),
 }}
 fn name(self)->&'static str{match self{Self::OneForOne=>"one_for_one",Self::OneForAll=>"one_for_all",Self::RestForOne=>"rest_for_one"}}
}
struct Group{strategy:RestartStrategy,limit:usize,window:Duration,history:VecDeque<Instant>,backoff:Option<Backoff>,failures:u32,stable_since:Option<Instant>}
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct LifecycleStats{pub actors:usize,pub monitors:usize,pub links:usize,pub children:usize,pub supervisors:usize,pub starting:usize,pub backoff:usize,pub names:usize,pub exit_signals:usize,pub restarts:u64,pub restart_batches:u64,pub exits:u64}
struct Monitor{observer:u64,target:u64,actor_type:u128,event:Option<ExitReason>,waiting:bool}
pub const DEFAULT_CHILD_SHUTDOWN_MS:u64=5_000;
struct Child{parent:u64,actor_type:u128,current:Option<u64>,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,
 policy:RestartPolicy,limit:usize,window:Duration,shutdown_ms:u64,history:VecDeque<Instant>,start:Option<StartupSpec>,context:Options,phase:Phase,failures:u64,last_error:String}
#[derive(Clone)]
pub(crate) struct ExitSignal{pub serial:u64,pub actor_id:u64,pub reason:ExitReason}
impl ExitSignal{pub(crate) fn value(&self)->Value{Value::Record(vec![Value::U64(self.actor_id),self.reason.value()])}}
#[derive(Default)]
struct Trapping{enabled:bool,waiting:bool,signals:VecDeque<ExitSignal>}
#[derive(Default)]
pub(super) struct Lifecycle{
 draining:HashSet<u64>,
 shutting_down:BinaryHeap<Reverse<(Instant,u64)>>,
 monitors:HashMap<u64,Monitor>,
 monitors_by_target:HashMap<u64,HashSet<u64>>,
 monitors_by_observer:HashMap<u64,HashSet<u64>>,
 links:HashSet<(u64,u64)>,
 links_by_actor:HashMap<u64,HashSet<u64>>,
 children:BTreeMap<u64,Child>,
 children_by_parent:HashMap<u64,BTreeSet<u64>>,
 child_by_current:HashMap<u64,u64>,
 deferred_starts:HashSet<u64>,
 groups:HashMap<u64,Group>,
 starts:HashMap<u64,StartRun>,
 pending:HashMap<u64,RestartBatch>,
 retiring:HashMap<u64,Arc<AtomicBool>>,
 finished_budgets:Vec<Arc<crate::owned_async::SharedBudget>>,
 exit_contexts:HashMap<u64,Options>,
 traps:HashMap<u64,Trapping>,
 restarts:u64,
 restart_batches:u64,
 exits:u64,
}
fn stop_child_gracefully(life:&mut Lifecycle,actor:&Arc<ScheduledActor>,shutdown_ms:u64){
 if shutdown_ms==0{
  actor.stop_with_reason(ExitReason::Shutdown);
 }else if actor.begin_shutdown(ExitReason::Shutdown){
  let deadline=Instant::now().checked_add(Duration::from_millis(shutdown_ms)).unwrap_or_else(Instant::now);
  life.shutting_down.push(Reverse((deadline,actor.id)));
 }
}
impl Lifecycle{
 fn insert_child(&mut self,id:u64,child:Child){
  let parent=child.parent;
  let current=child.current;
  self.children_by_parent.entry(parent).or_default().insert(id);
  if let Some(cur)=current{self.child_by_current.insert(cur,id);}
  if child.phase==Phase::Starting{self.deferred_starts.insert(id);}
  self.children.insert(id,child);
 }
 fn remove_child(&mut self,id:u64)->Option<Child>{
  let child=self.children.remove(&id)?;
  self.deferred_starts.remove(&id);
  if let Some(set)=self.children_by_parent.get_mut(&child.parent){
   set.remove(&id);
   if set.is_empty(){self.children_by_parent.remove(&child.parent);}
  }
  if let Some(cur)=child.current{
   if self.child_by_current.get(&cur)==Some(&id){self.child_by_current.remove(&cur);}
  }
  Some(child)
 }
 fn set_child_current(&mut self,id:u64,new_current:Option<u64>){
  if let Some(child)=self.children.get_mut(&id){
   if let Some(old)=child.current{
    if self.child_by_current.get(&old)==Some(&id){self.child_by_current.remove(&old);}
   }
   child.current=new_current;
   if let Some(cur)=new_current{self.child_by_current.insert(cur,id);}
  }
 }
 fn has_children_for(&self,parent:u64)->bool{
  self.children_by_parent.get(&parent).is_some_and(|s|!s.is_empty())
 }
 pub(super) fn observer_children(&self,after:Option<u64>,limit:usize)->Vec<super::observer::ChildInfo>{
  use std::ops::Bound::{Excluded,Unbounded};
  self.children.range((after.map_or(Unbounded,Excluded),Unbounded)).take(limit).map(|(&id,c)|super::observer::ChildInfo{
   id,parent:c.parent,current:c.current,kind:c.actor_type,phase:c.phase.name(),policy:c.policy,
   strategy:self.groups.get(&c.parent).map_or("one_for_one",|g|g.strategy.name()),
   failures:c.failures,
   last_error:c.last_error.chars().take(120).collect(),
  }).collect()
 }
 pub(super) fn observer_counts(&self,names_count:usize)->(usize,usize,usize,u64,u64){(self.groups.len(),self.children.len(),names_count,self.restarts,self.exits)}
 pub(super) fn observer_lifecycle_summary(&self,names_count:usize)->super::observer::LifecycleSummary{
  super::observer::LifecycleSummary{
   groups:self.groups.len(),
   children:self.children.len(),
   names:names_count,
   links:self.links.len(),
   monitors:self.monitors.len(),
   traps_enabled:self.traps.values().filter(|t|t.enabled).count(),
   exit_signals:self.traps.values().map(|t|t.signals.len()).sum(),
   restarts:self.restarts,
   exits:self.exits,
  }
 }
 pub(super) fn observer_supervision_info(&self,owner:&Owner,parent:u64)->super::observer::SupervisionSnapshot{
  let now=Instant::now();
  let group=self.groups.get(&parent);
  let strategy=group.map_or(RestartStrategy::OneForOne,|g|g.strategy);
  let mut total=0usize;let mut running=0usize;let mut starting=0usize;let mut backoff=0usize;
  if let Some(keys)=self.children_by_parent.get(&parent){
   total=keys.len();
   for key in keys{
    if let Some(c)=self.children.get(key){
     if c.current.is_some_and(|id|owner.directory.get(id).is_some_and(|a|a.is_ready())){running+=1;}
     if c.phase==Phase::Starting{starting+=1;}
     if c.phase==Phase::Backoff{backoff+=1;}
    }
   }
  }
  let retry=self.pending.get(&parent).map_or(0,|batch|startup::remaining_ms(batch.at));
  let recent=group.map_or(0,|g|g.history.iter().filter(|at|now.saturating_duration_since(**at)<g.window).count());
  super::observer::SupervisionSnapshot{
   configured:group.is_some(),
   strategy:strategy.name(),
   max_restarts:group.map_or(0,|g|g.limit as u64),
   window_ms:group.map_or(0,|g|g.window.as_millis() as u64),
   recent_restarts:recent as u64,
   children:total as u64,
   running:running as u64,
   starting:starting as u64,
   backoff:backoff as u64,
   failures:group.map_or(0,|g|g.failures as u64),
   next_retry_ms:retry,
  }
 }
 pub(super) fn observer_actor_relations(&self,names:&NameRegistry,id:u64)->super::observer::ActorRelations{
  let registered_names=names.observer_names_for_actor(id,16);
  let mut links:Vec<u64>=self.links_by_actor.get(&id).into_iter().flat_map(|s|s.iter().copied()).take(48).collect();
  links.sort_unstable();
  let mut monitors_out:Vec<(u64,u64)>=self.monitors_by_observer.get(&id).into_iter().flat_map(|s|s.iter().filter_map(|ref_id|self.monitors.get(ref_id).map(|m|(*ref_id,m.target)))).take(48).collect();
  monitors_out.sort_unstable_by_key(|&(ref_id,_)|ref_id);
  let mut monitored_by:Vec<(u64,u64)>=self.monitors_by_target.get(&id).into_iter().flat_map(|s|s.iter().filter_map(|ref_id|self.monitors.get(ref_id).map(|m|(*ref_id,m.observer)))).take(48).collect();
  monitored_by.sort_unstable_by_key(|&(ref_id,_)|ref_id);
  let supervisor=self.child_by_current.get(&id).and_then(|spec|self.children.get(spec)).map(|c|c.parent);
  let children:Vec<(u64,Option<u64>,&'static str)>=self.children_by_parent.get(&id).into_iter().flat_map(|s|s.iter().filter_map(|&spec|self.children.get(&spec).map(|c|(spec,c.current,c.phase.name())))).take(48).collect();
  let (trap_exit,exit_signals)=self.traps.get(&id).map_or((false,0),|t|(t.enabled,t.signals.len()));
  super::observer::ActorRelations{registered_names,links,monitors_out,monitored_by,supervisor,children,trap_exit,exit_signals}
 }
 pub(super) fn upgraded_children(&self,catalog:&crate::local_actor::Catalog)->Result<Vec<(u64,Arc<Plan>)>,Fault>{
  if self.pending()!=0||self.children.values().any(|child|matches!(child.phase,Phase::Starting|Phase::Backoff)){return Err(invalid("supervision must settle before group publication"));}
  self.children.iter().map(|(id,child)|{
   let plan=catalog.plans().values().find(|plan|plan.contract().actor_type_id==child.actor_type).ok_or_else(||invalid("new catalog lacks a supervised Actor type"))?;
   // Restart recipes use the new initial state. Live state compatibility
   // is checked against the previous catalog before staging.
   child.plan.contract().require_upgrade_handlers(plan.contract()).map_err(|error|invalid(error.0))?;Ok((*id,Arc::clone(plan)))
  }).collect()
 }
 pub(super) fn install_shell_children(&mut self,plans:&BTreeMap<u128,(&String,&Arc<Plan>)>,catalog:&crate::local_actor::Catalog){
  for child in self.children.values_mut(){
   if let Some((name,plan))=plans.get(&child.actor_type){
    child.plan=Arc::clone(plan);child.image=catalog.actor_image(name);
   }
  }
 }
 pub(super) fn install_children(&mut self,updates:Vec<(u64,Arc<Plan>)>,image:Arc<CodeImage>)->Vec<(Arc<Plan>,Arc<CodeImage>)>{
  let mut retired=Vec::with_capacity(updates.len());
  for(id,plan)in updates{if let Some(child)=self.children.get_mut(&id){retired.push((std::mem::replace(&mut child.plan,plan),std::mem::replace(&mut child.image,Arc::clone(&image))));}}
  retired
 }
 fn insert_monitor(&mut self,id:u64,monitor:Monitor){
  self.monitors_by_target.entry(monitor.target).or_default().insert(id);
  self.monitors_by_observer.entry(monitor.observer).or_default().insert(id);
  self.monitors.insert(id,monitor);
 }
 fn remove_monitor(&mut self,id:u64)->Option<Monitor>{
  let monitor=self.monitors.remove(&id)?;
  if let Some(set)=self.monitors_by_target.get_mut(&monitor.target){
   set.remove(&id);
   if set.is_empty(){self.monitors_by_target.remove(&monitor.target);}
  }
  if let Some(set)=self.monitors_by_observer.get_mut(&monitor.observer){
   set.remove(&id);
   if set.is_empty(){self.monitors_by_observer.remove(&monitor.observer);}
  }
  Some(monitor)
 }
 fn insert_link(&mut self,a:u64,b:u64)->bool{
  let key=pair(a,b);
  if !self.links.insert(key){return false;}
  self.links_by_actor.entry(key.0).or_default().insert(key.1);
  self.links_by_actor.entry(key.1).or_default().insert(key.0);
  true
 }
 fn remove_link(&mut self,a:u64,b:u64)->bool{
  let key=pair(a,b);
  if !self.links.remove(&key){return false;}
  if let Some(set)=self.links_by_actor.get_mut(&key.0){
   set.remove(&key.1);
   if set.is_empty(){self.links_by_actor.remove(&key.0);}
  }
  if let Some(set)=self.links_by_actor.get_mut(&key.1){
   set.remove(&key.0);
   if set.is_empty(){self.links_by_actor.remove(&key.1);}
  }
  true
 }
 pub(super) fn clear(&mut self){self.draining.clear();self.shutting_down.clear();self.monitors.clear();self.monitors_by_target.clear();self.monitors_by_observer.clear();self.links.clear();self.links_by_actor.clear();self.children.clear();self.children_by_parent.clear();self.child_by_current.clear();self.deferred_starts.clear();self.groups.clear();self.starts.clear();self.pending.clear();self.retiring.clear();self.finished_budgets.clear();self.exit_contexts.clear();self.traps.clear();}
 pub(super) fn pending(&self)->usize{self.starts.len()+self.pending.len()+self.retiring.len()+self.finished_budgets.len()}
 pub(super) fn take_start_calls(&mut self)->Vec<Call>{std::mem::take(&mut self.starts).into_values().map(|run|run.call.into_inner().unwrap_or_else(|e|e.into_inner())).collect()}
 pub(super) fn isolates_failure(&self,id:u64)->bool{
  self.monitors_by_target.contains_key(&id)||self.links_by_actor.get(&id).is_some_and(|peers|{
   peers.iter().any(|peer|self.traps.get(peer).is_some_and(|trap|trap.enabled))
  })
 }
}
fn active(owner:&Owner,actors:&ActorsState,id:u64)->bool{!actors.closed&&owner.directory.get(id).is_some_and(|actor|!actor.is_closed())}
fn pair(a:u64,b:u64)->(u64,u64){if a<b{(a,b)}else{(b,a)}}
fn owned_monitor(life:&mut Lifecycle,observer:u64,id:u64,actor_type:u128)->Result<&mut Monitor,Fault>{
 let monitor=life.monitors.get_mut(&id).ok_or_else(||invalid("unknown or consumed MonitorRef"))?;
 if monitor.observer!=observer||monitor.actor_type!=actor_type{return Err(invalid("MonitorRef belongs to a different Actor or target type"));}Ok(monitor)
}
fn owned_monitor_ref(life:&Lifecycle,observer:u64,id:u64,actor_type:u128)->Result<&Monitor,Fault>{
 let monitor=life.monitors.get(&id).ok_or_else(||invalid("unknown or consumed MonitorRef"))?;
 if monitor.observer!=observer||monitor.actor_type!=actor_type{return Err(invalid("MonitorRef belongs to a different Actor or target type"));}Ok(monitor)
}
struct ReportCredit<'a>(&'a AtomicUsize);
impl Drop for ReportCredit<'_>{fn drop(&mut self){self.0.fetch_sub(1,Ordering::AcqRel);}}
impl Owner{
 pub(crate) fn remote_link_actor(&self,id:u64)->Result<Arc<ScheduledActor>,Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  self.directory.get(id).filter(|actor|!actor.is_closed()).ok_or(Fault::Cancelled)
 }
 /// True means the driver must enqueue the original remote signal. A
 /// connection loss is abnormal link failure, never proof of remote death.
 pub(crate) fn remote_link_exit(&self,id:u64,event:&cel_distributed::rpc::MonitorEvent,full:bool)->bool{
  use cel_distributed::rpc::{MonitorReason,RemoteExit};
  let _actors=self.read_actors();let Some(actor)=self.directory.get(id).filter(|actor|!actor.is_closed())else{return false};
  let life=self.read_life();
  if life.traps.get(&id).is_some_and(|trap|trap.enabled){
   if full{actor.stop_with_reason(ExitReason::failed("remote exit signal mailbox capacity reached"));return false;}
   return true;
  }
  let abnormal=!matches!(event.reason,MonitorReason::Remote(RemoteExit::Normal|RemoteExit::Stopped|RemoteExit::Shutdown));
  if abnormal{actor.stop_with_reason(ExitReason::failed(format!("remote link {}: {} / {}",event.peer.name,event.reason.kind(),event.reason.name())));}
  false
 }
 fn mark_actor_lifecycle(&self,id:u64){if let Some(actor)=self.directory.get(id){actor.mark_lifecycle();}}
 pub(crate) fn lifecycle_stats(&self)->LifecycleStats{
  let _actors=self.read_actors();let life=self.read_life();LifecycleStats{actors:self.directory.len(),monitors:life.monitors.len(),links:life.links.len(),children:life.children.len(),supervisors:life.groups.len(),starting:life.starts.len(),backoff:life.children.values().filter(|child|child.phase==Phase::Backoff).count(),names:self.names.len(),exit_signals:life.traps.values().map(|trap|trap.signals.len()).sum(),restarts:life.restarts,restart_batches:life.restart_batches,exits:life.exits.saturating_add(self.direct_exits.load(Ordering::Relaxed))}
 }
 pub(crate) fn configure_supervision(&self,parent:u64,strategy:RestartStrategy,limit:u64,window:u64)->Result<(),Fault>{
  validate_intensity(limit,window)?;let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  if let Some(group)=life.groups.get(&parent){
   return if group.strategy==strategy&&group.limit==limit as usize&&group.window==Duration::from_millis(window){Ok(())}else{Err(invalid("supervision configuration is fixed for the parent lifetime"))};
  }
  if life.has_children_for(parent){return Err(invalid("configure supervision before adding children"));}
  self.mark_actor_lifecycle(parent);
  life.groups.insert(parent,Group{strategy,limit:limit as usize,window:Duration::from_millis(window),history:VecDeque::new(),backoff:None,failures:0,stable_since:None});Ok(())
 }
 pub(crate) fn supervision_info(&self,parent:u64)->Result<Value,Fault>{
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}let life=self.read_life();let now=Instant::now();
  let group=life.groups.get(&parent);let strategy=group.map_or(RestartStrategy::OneForOne,|group|group.strategy);
  let mut total=0usize;let mut running=0usize;let mut starting=0usize;let mut backoff=0usize;
  if let Some(keys)=life.children_by_parent.get(&parent){
   total=keys.len();
   for key in keys{
    if let Some(child)=life.children.get(key){
     if child.current.is_some_and(|id|self.directory.get(id).is_some_and(|actor|actor.is_ready())){running+=1;}
     if child.phase==Phase::Starting{starting+=1;}
     if child.phase==Phase::Backoff{backoff+=1;}
    }
   }
  }
  let retry=life.pending.get(&parent).map_or(0,|batch|startup::remaining_ms(batch.at));
  let recent=group.map_or(0,|group|group.history.iter().filter(|at|now.saturating_duration_since(**at)<group.window).count());
  Ok(Value::Record(vec![Value::Bool(group.is_some()),Value::Text(strategy.name().into()),Value::U64(group.map_or(0,|group|group.limit as u64)),
   Value::U64(group.map_or(0,|group|group.window.as_millis() as u64)),Value::U64(recent as u64),Value::U64(total as u64),Value::U64(running as u64),
   Value::U64(starting as u64),Value::U64(backoff as u64),Value::U64(group.map_or(0,|group|group.failures as u64)),Value::U64(retry)]))
 }
 pub(crate) fn trap_exit(&self,caller:u64,enabled:bool)->Result<bool,Fault>{
  let actors=self.read_actors();if !active(self,&actors,caller){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  self.mark_actor_lifecycle(caller);
  if !active(self,&actors,caller){return Err(Fault::Cancelled);}
  let trap=life.traps.entry(caller).or_default();let old=trap.enabled;trap.enabled=enabled;Ok(old)
 }
 pub(crate) fn claim_exit(&self,caller:u64)->Result<(),Fault>{
  let actors=self.read_actors();if !active(self,&actors,caller){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  self.mark_actor_lifecycle(caller);
  if !active(self,&actors,caller){return Err(Fault::Cancelled);}
  let trap=life.traps.entry(caller).or_default();if trap.waiting{return Err(invalid("Actor already has an exit-signal waiter"));}trap.waiting=true;Ok(())
 }
 pub(crate) fn poll_exit(&self,caller:u64)->Result<Option<ExitSignal>,Fault>{
  let actors=self.read_actors();if !active(self,&actors,caller){return Err(Fault::Cancelled);}Ok(self.read_life().traps.get(&caller).and_then(|trap|trap.signals.front().cloned()))
 }
 pub(crate) fn release_exit(&self,caller:u64){if let Some(trap)=self.write_life().traps.get_mut(&caller){trap.waiting=false;}}
 pub(crate) fn complete_exit(&self,caller:u64,serial:u64){
  if let Some(trap)=self.write_life().traps.get_mut(&caller){if trap.signals.front().is_some_and(|signal|signal.serial==serial){trap.signals.pop_front();}trap.waiting=false;}
 }
 pub(crate) fn register(&self,target:u64,actor_type:u128,name:&str,remove:bool)->Result<bool,Fault>{
  validate_name(name)?;let actors=self.read_actors();if actors.closed{return Err(Fault::Cancelled);}
  if remove{
   return Ok(self.names.remove(name,target,actor_type));
  }
  let Some(actor)=self.directory.get(target) else{return Err(invalid("cannot register a stale ActorRef"));};
  actor.mark_lifecycle();
  if actor.actor_type!=actor_type||actor.is_closed(){return Err(invalid("cannot register a stale ActorRef"));}
  if !self.names.insert(name,target,actor_type){return Ok(false);}
  if actor.is_closed(){
   self.names.remove(name,target,actor_type);
   return Err(invalid("cannot register a stale ActorRef"));
  }
  Ok(true)
 }
 pub(crate) fn whereis(&self,actor_type:u128,name:&str)->Result<Option<u64>,Fault>{
  validate_name(name)?;
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  Ok(self.names.get(name).filter(|(id,ty)|*ty==actor_type&&self.directory.get(*id).is_some_and(|actor|actor.is_ready())).map(|(id,_)|id))
 }
 pub(crate) fn monitor(&self,observer:u64,target:u64,actor_type:u128)->Result<u64,Fault>{
  let actors=self.read_actors();if !active(self,&actors,observer){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  self.mark_actor_lifecycle(observer);
  let event=match self.directory.get(target){
   Some(actor) if actor.actor_type!=actor_type=>return Err(invalid("monitor target Actor type mismatch")),
   Some(actor)=>{actor.mark_lifecycle();actor.exit_reason()},None=>Some(ExitReason::NoProcess),
  };
  let id=self.env.fresh_misc_id()?;life.insert_monitor(id,Monitor{observer,target,actor_type,event,waiting:false});Ok(id)
 }
 pub(crate) fn monitor_target(&self,observer:u64,id:u64,actor_type:u128)->Result<u64,Fault>{
  let life=self.read_life();Ok(owned_monitor_ref(&life,observer,id,actor_type)?.target)
 }
 pub(crate) fn claim_down(&self,observer:u64,id:u64,actor_type:u128)->Result<(),Fault>{
  let mut life=self.write_life();let monitor=owned_monitor(&mut life,observer,id,actor_type)?;
  if monitor.waiting{return Err(invalid("MonitorRef already has a down waiter"));}monitor.waiting=true;Ok(())
 }
 pub(crate) fn poll_down(&self,observer:u64,id:u64,actor_type:u128)->Result<Option<ExitReason>,Fault>{
  let life=self.read_life();Ok(owned_monitor_ref(&life,observer,id,actor_type)?.event.clone())
 }
 pub(crate) fn complete_down(&self,observer:u64,id:u64,actor_type:u128){
  let mut life=self.write_life();if owned_monitor(&mut life,observer,id,actor_type).is_ok(){life.remove_monitor(id);}
 }
 pub(crate) fn release_down(&self,observer:u64,id:u64,actor_type:u128){
  let mut life=self.write_life();if let Ok(monitor)=owned_monitor(&mut life,observer,id,actor_type){monitor.waiting=false;}
 }
 pub(crate) fn demonitor(&self,observer:u64,id:u64,actor_type:u128)->Result<bool,Fault>{
  let mut life=self.write_life();if !life.monitors.contains_key(&id){return Ok(false);}
  owned_monitor(&mut life,observer,id,actor_type)?;life.remove_monitor(id);Ok(true)
 }
 pub(crate) fn link(&self,caller:u64,target:u64,actor_type:u128,remove:bool)->Result<bool,Fault>{
  let actors=self.read_actors();if !active(self,&actors,caller){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  if self.directory.get(target).is_some_and(|actor|actor.actor_type!=actor_type){return Err(invalid("link target Actor type mismatch"));}
  if remove{return Ok(life.remove_link(caller,target));}
  let Some(target_actor)=self.directory.get(target) else{return Err(invalid("cannot link a stale ActorRef"));};
  self.mark_actor_lifecycle(caller);
  target_actor.mark_lifecycle();
  if target_actor.actor_type!=actor_type||target_actor.is_closed(){return Err(invalid("cannot link a stale ActorRef"));}
  if caller==target{return Ok(false);}
  Ok(life.insert_link(caller,target))
 }
 pub(crate) fn exit_actor(&self,target:u64,actor_type:u128,reason:&str,context:Options)->Result<(),Fault>{
  if self.closed_atomic.load(Ordering::Acquire){return Err(Fault::Cancelled);}
  let actor=self.directory.get(target).filter(|actor|actor.actor_type==actor_type&&!actor.is_closed()).ok_or_else(||if self.closed_atomic.load(Ordering::Acquire){Fault::Cancelled}else{invalid("stale ActorRef or Actor type mismatch")})?;
  actor.stop_with_context(ExitReason::failed(reason),Some(context));Ok(())
 }
 pub(crate) fn supervise(&self,parent:u64,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,policy:RestartPolicy,limit:u64,window:u64,context:Options)->Result<u64,Fault>{
  self.supervise_inner_shutdown(parent,plan,image,capacity,policy,limit,window,DEFAULT_CHILD_SHUTDOWN_MS,context,None)
 }
 pub(crate) fn supervise_with_shutdown(&self,parent:u64,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,policy:RestartPolicy,limit:u64,window:u64,shutdown_ms:u64,context:Options)->Result<u64,Fault>{
  self.supervise_inner_shutdown(parent,plan,image,capacity,policy,limit,window,shutdown_ms,context,None)
 }
 pub(crate) fn stop_children(&self,parent:u64)->Result<u64,Fault>{
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  self.mark_actor_lifecycle(parent);
  life.draining.insert(parent);
  if let Some(batch)=life.pending.remove(&parent){for key in batch.replace{if let Some(child)=life.children.get_mut(&key){child.phase=Phase::Stopped;child.last_error="supervisor is stopping children".into();}}}
  let owned:Vec<u64>=life.children_by_parent.get(&parent).into_iter().flat_map(|s|s.iter().copied()).collect();
  let mut stopped=0u64;
  for key in owned.into_iter().rev(){
   if let Some(child)=life.remove_child(key){
    stopped+=1;
    if let Some(actor)=child.current.and_then(|id|self.directory.get(id)).filter(|actor|!actor.is_closed()){
     stop_child_gracefully(&mut life,&actor,child.shutdown_ms);
    }
   }
  }
  Ok(stopped)
 }
 pub(crate) fn drain_supervision(&self,parent:u64)->Result<bool,Fault>{
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  self.mark_actor_lifecycle(parent);
  let changed=life.draining.insert(parent);
  if let Some(batch)=life.pending.remove(&parent){for key in batch.replace{if let Some(child)=life.children.get_mut(&key){child.phase=Phase::Stopped;child.last_error="supervisor is draining".into();}}}
  let starting:Vec<(u64,Option<u64>)>=life.children_by_parent.get(&parent).into_iter().flat_map(|s|s.iter().filter_map(|&key|{
   let child=life.children.get(&key)?;
   (child.phase==Phase::Starting).then_some((key,child.current))
  })).collect();
  for(key,current)in starting{if let Some(child)=life.children.get_mut(&key){child.phase=Phase::Stopped;child.last_error="supervisor is draining".into();}
if let Some(actor)=current.and_then(|id|self.directory.get(id)){actor.stop_with_reason(ExitReason::Shutdown);}}
  Ok(changed)
 }
 fn supervise_inner(&self,parent:u64,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,policy:RestartPolicy,limit:u64,window:u64,context:Options,start:Option<StartupSpec>)->Result<u64,Fault>{
  self.supervise_inner_shutdown(parent,plan,image,capacity,policy,limit,window,DEFAULT_CHILD_SHUTDOWN_MS,context,start)
 }
 fn supervise_inner_shutdown(&self,parent:u64,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,policy:RestartPolicy,limit:u64,window:u64,shutdown_ms:u64,mut context:Options,start:Option<StartupSpec>)->Result<u64,Fault>{
  validate_intensity(limit,window)?;
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  if life.draining.contains(&parent){return Err(invalid("supervisor is draining"));}
  if self.directory.len()>=self.config.max_actors{return Err(invalid("supervised child capacity reached"));}
  startup::validate_arguments(&life,start.as_ref())?;context=startup::inherit_context(startup::supervision_context(&life,parent,context),None);
  let actor=self.build_actor(Arc::clone(&plan),Arc::clone(&image),capacity,true,true).map_err(|e|invalid(format!("supervised spawn: {e:?}")))?;
  let initializing=start.is_some();if initializing{actor.gate_startup();}
  self.mark_actor_lifecycle(parent);
  actor.mark_lifecycle();
  let id=self.env.fresh_misc_id()?;let actor_type=actor.actor_type;let current=Some(actor.id);if !self.publish_actor_bounded(&actor){return Err(invalid("supervised child capacity reached"));}
  life.insert_child(id,Child{parent,actor_type,current,plan,image,capacity,policy,limit:limit as usize,window:Duration::from_millis(window),shutdown_ms,history:VecDeque::new(),start,context,
   phase:if initializing{Phase::Starting}else{Phase::Ready},failures:0,last_error:String::new()});
  if initializing{startup::launch(self,&actors,&mut life,id);}Ok(id)
 }
 pub(crate) fn child(&self,parent:u64,id:u64,actor_type:u128)->Result<u64,Fault>{
  self.child_status(parent,id,actor_type)?.ok_or_else(||invalid("supervised child is not running"))
 }
 pub(crate) fn child_status(&self,parent:u64,id:u64,actor_type:u128)->Result<Option<u64>,Fault>{
  let _actors=self.read_actors();let life=self.read_life();let child=life.children.get(&id).filter(|child|child.parent==parent&&child.actor_type==actor_type).ok_or_else(||invalid("unknown ChildRef or different owner/type"))?;
  Ok(child.current.filter(|&id|self.directory.get(id).is_some_and(|actor|actor.is_ready())))
 }
 pub(crate) fn terminate_child(&self,parent:u64,id:u64,actor_type:u128)->Result<bool,Fault>{
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  let child=life.children.get(&id).filter(|child|child.parent==parent&&child.actor_type==actor_type).ok_or_else(||invalid("unknown ChildRef or different owner/type"))?;
  let current=child.current;let pending=life.pending.get_mut(&parent).is_some_and(|batch|{let old=batch.replace.len();batch.replace.retain(|key|*key!=id);old!=batch.replace.len()});
  if life.pending.get(&parent).is_some_and(|batch|batch.replace.is_empty()){life.pending.remove(&parent);}
  let child=life.children.get_mut(&id).unwrap();child.phase=Phase::Stopped;child.last_error="child administratively stopped".into();
  let shutdown_ms=child.shutdown_ms;
  if let Some(actor)=current.and_then(|id|self.directory.get(id)).filter(|actor|!actor.is_closed()){stop_child_gracefully(&mut life,&actor,shutdown_ms);Ok(true)}else{Ok(pending)}
 }
 pub(crate) fn set_child_shutdown(&self,parent:u64,id:u64,actor_type:u128,shutdown_ms:u64)->Result<(),Fault>{
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  let child=life.children.get_mut(&id).filter(|child|child.parent==parent&&child.actor_type==actor_type).ok_or_else(||invalid("unknown ChildRef or different owner/type"))?;
  child.shutdown_ms=shutdown_ms;
  Ok(())
 }
 pub(crate) fn restart_child(&self,parent:u64,id:u64,actor_type:u128,mut context:Options)->Result<u64,Fault>{
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  if life.draining.contains(&parent){return Err(invalid("supervisor is draining"));}
  let child=life.children.get(&id).filter(|child|child.parent==parent&&child.actor_type==actor_type).ok_or_else(||invalid("unknown ChildRef or different owner/type"))?;
  if child.current.is_some(){return Err(invalid("terminate and retire a child before manual restart"));}
  if life.pending.contains_key(&parent){return Err(invalid("supervisor already has a pending restart batch"));}
  context=startup::exit_context(startup::supervision_context(&life,parent,context),&child.context);
  check_restart_budget(&mut life,parent,&[id],Instant::now())?;
  if self.directory.len()>=self.config.max_actors{return Err(invalid("supervisor replacement capacity reached"));}
  let child=&life.children[&id];
  let actor=self.build_actor(Arc::clone(&child.plan),Arc::clone(&child.image),child.capacity,true,true).map_err(|error|invalid(format!("manual child restart: {error:?}")))?;
  let initializing=child.start.is_some()||!life.retiring.is_empty();if initializing{actor.gate_startup();}
  actor.mark_lifecycle();
  let replacement=actor.id;if !self.publish_actor_bounded(&actor){return Err(invalid("supervisor replacement capacity reached"));}
  let now=Instant::now();
  life.set_child_current(id,Some(replacement));
  {
   let child=life.children.get_mut(&id).unwrap();
   child.history.push_back(now);
   child.context=context;
   child.phase=if initializing{Phase::Starting}else{Phase::Ready};
  }
  if initializing{life.deferred_starts.insert(id);}
  if let Some(group)=life.groups.get_mut(&parent){group.history.push_back(now);}
  life.restarts=life.restarts.saturating_add(1);life.restart_batches=life.restart_batches.saturating_add(1);if initializing{startup::launch(self,&actors,&mut life,id);}Ok(replacement)
 }
 pub(crate) fn unsupervise(&self,parent:u64,id:u64,actor_type:u128)->Result<(),Fault>{
  let _actors=self.read_actors();let mut life=self.write_life();let child=life.children.get(&id).filter(|child|child.parent==parent&&child.actor_type==actor_type).ok_or_else(||invalid("unknown ChildRef or different owner/type"))?;
  let current=child.current;let shutdown_ms=child.shutdown_ms;life.remove_child(id);
  if let Some(batch)=life.pending.get_mut(&parent){batch.replace.retain(|key|*key!=id);}
  if life.pending.get(&parent).is_some_and(|batch|batch.replace.is_empty()){life.pending.remove(&parent);}
  if let Some(actor)=current.and_then(|id|self.directory.get(id)){stop_child_gracefully(&mut life,&actor,shutdown_ms);}Ok(())
 }
 pub(crate) fn reap_stopped(&self){
  let mut retired=Vec::new();let mut reports=Vec::new();let actors=self.read_actors();if actors.closed{return;}
  let mut life=self.write_life();
  if !life.shutting_down.is_empty(){
   let now=Instant::now();
   while let Some(&Reverse((deadline,_)))=life.shutting_down.peek(){
    if now<deadline{break;}
    let Reverse((_,actor_id))=life.shutting_down.pop().unwrap();
    if let Some(actor)=self.directory.get(actor_id){
     if !actor.is_closed(){actor.stop_with_reason(ExitReason::Shutdown);}
    }
   }
  }
  life.retiring.retain(|_,done|!done.load(Ordering::Acquire));
  startup::poll_starts(self,&mut life,&mut reports);
  let mut seeds=BTreeSet::new();
  loop{
   life=drain_exits(self,&actors,life,&mut seeds,&mut retired);
   seeds.retain(|key|life.children.contains_key(key));
   let Some(first)=seeds.first().copied() else{break;};let parent=life.children[&first].parent;
   let mut triggers=seeds.iter().filter(|key|life.children[key].parent==parent).copied().collect::<BTreeSet<_>>();
   seeds.retain(|key|!triggers.contains(key));if !active(self,&actors,parent){continue;}
   let previous=life.pending.remove(&parent);
   let context=previous.as_ref().map_or_else(||life.children[&first].context.clone(),|batch|batch.context.clone());
   if let Some(batch)=&previous{triggers.extend(batch.replace.iter().filter(|key|life.children.contains_key(key)).copied());}
   if let Some(error)=startup::context_error(&context){for key in &triggers{if let Some(child)=life.children.get_mut(key){child.phase=Phase::Failed;child.last_error=format!("restart canceled: {error:?}");}}continue;}
   let strategy=life.groups.get(&parent).map_or(RestartStrategy::OneForOne,|group|group.strategy);
   let earliest=*triggers.first().unwrap();
   let affected:Vec<u64>=life.children_by_parent.get(&parent).into_iter().flat_map(|s|s.iter().copied()).filter(|key|{
    let Some(child)=life.children.get(key) else{return false;};
    (child.current.is_some_and(|id|active(self,&actors,id))||triggers.contains(key))&&match strategy{
     RestartStrategy::OneForOne=>triggers.contains(key),RestartStrategy::OneForAll=>true,RestartStrategy::RestForOne=>*key>=earliest,
    }
   }).collect();
   let replace=affected.iter().filter(|key|life.children[key].policy!=RestartPolicy::Temporary).copied().collect::<Vec<_>>();
   let now=Instant::now();let budget=check_restart_budget(&mut life,parent,&replace,now);
   let retiring=retirement_size(&life,&affected);
   if let Err(error)=budget.and_then(|()|if self.directory.len().saturating_sub(retiring).saturating_add(replace.len())>self.config.max_actors{Err(invalid("supervisor replacement capacity reached"))}else{Ok(())}){
    fail_parent(self,parent,error);continue;
   }
   // Seal every old sibling in reverse creation order. No replacement is
   // published until old turns and all owned subtrees have been retired.
   for key in affected.iter().rev(){if let Some(actor)=life.children[key].current.and_then(|id|self.directory.get(id)){actor.stop_with_reason(ExitReason::Shutdown);}}
   life=drain_exits(self,&actors,life,&mut seeds,&mut retired);
   for key in &affected{seeds.remove(key);}
   if !active(self,&actors,parent){continue;}
   let at=previous.map_or_else(||startup::retry_at(&mut life,parent),|batch|batch.at);
   for key in &replace{life.children.get_mut(key).unwrap().phase=Phase::Backoff;}
   life.pending.insert(parent,RestartBatch{replace,at,context});
  }
  startup::process_due(self,&actors,&mut life,&mut retired);
  if life.retiring.is_empty()&&!life.deferred_starts.is_empty(){
   let waiting:Vec<u64>=std::mem::take(&mut life.deferred_starts).into_iter().filter(|key|{
    life.children.get(key).is_some_and(|child|child.phase==Phase::Starting&&child.current.is_some_and(|id|!life.starts.contains_key(&id)))
   }).collect();
   for key in waiting{
    if life.children[&key].start.is_some(){startup::launch(self,&actors,&mut life,key);}
    else if let Some(actor)=life.children[&key].current.and_then(|id|self.directory.get(id)){if actor.finish_startup(){life.children.get_mut(&key).unwrap().phase=Phase::Ready;}}
   }
  }
  startup::update_stability(&mut life);
  let finished_budgets=std::mem::take(&mut life.finished_budgets);
  // Keep reports in the logical pending set until their output/stats reach
  // the collector. Capture its handle under the close/admission seal too.
  let delivery=if reports.is_empty(){None}else{self.lifecycle_reports.fetch_add(1,Ordering::AcqRel);Some((lock(&self.local).as_ref().map(|driver|driver.handle()),ReportCredit(&self.lifecycle_reports)))};
  drop(life);drop(actors);
  self.retire_scoped_for_exited(&retired);
  drop(retired);
  for budget in finished_budgets{self.cancel_request(&budget);}
  if let Some((Some(handle),_credit))=delivery{for report in reports{handle.collect(report);}}
  self.maybe_reclaim_idle_caches();
 }
 /// Low-frequency bounded-page idle cache reclamation driven automatically by
 /// `reap_stopped`/`maintain`. Advances one 64-Actor page every 16 ticks and
 /// wraps around to cover newly idle Actors without holding `life` or `actors`.
 fn maybe_reclaim_idle_caches(&self){
  let tick=self.idle_reclaim_ticks.fetch_add(1,Ordering::Relaxed);
  if tick&15!=0{return;}
  let cur=self.idle_reclaim_cursor.load(Ordering::Relaxed);
  let after=(cur!=0).then_some(cur);
  let page=self.directory.snapshot_page(after,64);
  let next=page.last().map_or(0,|(id,_)|*id);
  for (_,actor) in page{actor.reclaim_idle_caches();}
  self.idle_reclaim_cursor.store(next,Ordering::Relaxed);
 }
 pub(super) fn collect_start_reports(&self,reports:Vec<crate::async_actor::CallReport>){
  let handle=lock(&self.local).as_ref().map(|driver|driver.handle());if let Some(handle)=handle{for report in reports{handle.collect(report);}}
 }
}
fn validate_intensity(limit:u64,window:u64)->Result<(),Fault>{
 if limit==0||window==0{Err(invalid("supervision requires positive restart limit and window"))}else{Ok(())}
}
fn prune(history:&mut VecDeque<Instant>,window:Duration,now:Instant){while history.front().is_some_and(|at|now.saturating_duration_since(*at)>=window){history.pop_front();}}
fn check_restart_budget(life:&mut Lifecycle,parent:u64,replace:&[u64],now:Instant)->Result<(),Fault>{
 if let Some(group)=life.groups.get_mut(&parent){prune(&mut group.history,group.window,now);if group.history.len().saturating_add(replace.len())>group.limit{return Err(invalid("supervisor group restart intensity exceeded"));}}
 for key in replace{let child=life.children.get_mut(key).ok_or_else(||invalid("unknown child during restart preflight"))?;
  prune(&mut child.history,child.window,now);if child.history.len()>=child.limit{return Err(invalid("supervisor child restart intensity exceeded"));}
 }Ok(())
}
fn fail_parent(owner:&Owner,parent:u64,error:Fault){if let Some(actor)=owner.directory.get(parent){actor.stop_with_reason(ExitReason::failed(format!("{error:?}")));}}
fn retirement_size(life:&Lifecycle,affected:&[u64])->usize{
 let mut ids=HashSet::new();
 let mut frontier=Vec::new();
 for key in affected{
  if let Some(cur)=life.children.get(key).and_then(|c|c.current){
   if ids.insert(cur){frontier.push(cur);}
  }
 }
 while let Some(parent)=frontier.pop(){
  if let Some(keys)=life.children_by_parent.get(&parent){
   for key in keys{
    if let Some(cur)=life.children.get(key).and_then(|c|c.current){
     if ids.insert(cur){frontier.push(cur);}
    }
   }
  }
 }
 ids.len()
}
// Lock hierarchy: `owner.pg` shard locks NEVER nest with `write_life`.
// When any exiting Actor joined/watched a pg scope, we release `write_life`,
// run `owner.pg.retire(id)` off-lock, and re-acquire `write_life` BEFORE
// publishing DOWN/EXIT events so external observers always see pg retired first.
fn drain_exits<'a>(owner:&'a Owner,actors:&ActorsState,mut life:std::sync::RwLockWriteGuard<'a,Lifecycle>,seeds:&mut BTreeSet<u64>,retired:&mut Vec<Arc<ScheduledActor>>)->std::sync::RwLockWriteGuard<'a,Lifecycle>{
 loop{
  let mut ids=std::mem::take(&mut *lock(&owner.exits));
  if ids.is_empty(){break;}
  // Maintain the prior BTreeMap traversal order within each retirement
  // batch. Do not retain the queue lock while consulting Actor state.
  ids.sort_unstable();ids.dedup();
  let stopped=ids.into_iter().filter_map(|id|owner.directory.get(id)
   .and_then(|actor|actor.exit_reason().map(|reason|(id,reason,actor.exit_context(),actor.has_pg())))).collect::<Vec<_>>();
  if stopped.is_empty(){continue;}
  let pg_ids:Vec<u64>=stopped.iter().filter(|(_,_,_,used_pg)|*used_pg).map(|(id,_,_,_)|*id).collect();
  if !pg_ids.is_empty(){
   drop(life);
   for id in pg_ids{owner.pg.retire(id);}
   life=owner.write_life();
  }
  for (id,reason,context,_used_pg) in stopped{
   let context=life.exit_contexts.remove(&id).or(context);
   // Registered names are released BEFORE DOWN/EXIT delivery (pg already retired off-lock above).
   owner.names.retire_actor(id);
   if let Some(actor)=owner.directory.remove_returning(id){if let Some(io)=owner.io_handle(){actor.close_owned_direct_sockets(&io);life.retiring.insert(id,io.retire_actor(id));}retired.push(actor);}life.exits=life.exits.saturating_add(1);life.draining.remove(&id);
   life.traps.remove(&id);life.groups.remove(&id);life.pending.remove(&id);
   if let Some(obs_ids)=life.monitors_by_observer.remove(&id){
    for mon_id in obs_ids{
     if let Some(mon)=life.monitors.remove(&mon_id){
      if let Some(set)=life.monitors_by_target.get_mut(&mon.target){
       set.remove(&mon_id);
       if set.is_empty(){life.monitors_by_target.remove(&mon.target);}
      }
     }
    }
   }
   if let Some(target_ids)=life.monitors_by_target.get(&id).cloned(){
    for mon_id in target_ids{
     if let Some(monitor)=life.monitors.get_mut(&mon_id){
      if monitor.event.is_none(){monitor.event=Some(reason.clone());}
     }
    }
   }
   let peers=life.links_by_actor.remove(&id).unwrap_or_default();
   for peer in peers{
    life.links.remove(&pair(id,peer));
    if let Some(set)=life.links_by_actor.get_mut(&peer){
     set.remove(&id);
     if set.is_empty(){life.links_by_actor.remove(&peer);}
    }
    if !active(owner,actors,peer){continue;}
    if life.traps.get(&peer).is_some_and(|trap|trap.enabled){
     match owner.env.fresh_misc_id(){Ok(serial)=>{let trap=life.traps.get_mut(&peer).unwrap();if trap.signals.len()>=65_536{trap.signals.pop_front();}trap.signals.push_back(ExitSignal{serial,actor_id:id,reason:reason.clone()});},Err(error)=>{if let Some(p)=owner.directory.get(peer){p.stop_with_reason(ExitReason::failed(format!("{error:?}")));}} }
    }else if reason.abnormal(){if let Some(p)=owner.directory.get(peer){p.stop_with_reason(ExitReason::failed(format!("linked Actor {id}: {reason:?}")));}}
   }
   let owned:Vec<u64>=life.children_by_parent.get(&id).into_iter().flat_map(|s|s.iter().copied()).collect();
   for key in owned.into_iter().rev(){seeds.remove(&key);if let Some(child)=life.remove_child(key){if let Some(actor)=child.current.and_then(|id|owner.directory.get(id)){stop_child_gracefully(&mut life,&actor,child.shutdown_ms);}}}
   if let Some(key)=life.child_by_current.remove(&id){
    let mut restart_parent=None;
    if let Some(child)=life.children.get_mut(&key){
     child.current=None;
     if let Some(context)=&context{child.context=startup::exit_context(context.clone(),&child.context);}
     if let ExitReason::Failed(message)=&reason{child.phase=Phase::Failed;child.last_error=message.clone();}
     else if child.phase!=Phase::Failed{child.phase=Phase::Stopped;}
     if child.phase==Phase::Failed{child.failures=child.failures.saturating_add(1);}
     if child.policy.restarts(&reason){restart_parent=Some(child.parent);}
    }
    if let Some(parent)=restart_parent{if !life.draining.contains(&parent){seeds.insert(key);}}
   }
  }
 }
 life
}
fn validate_name(name:&str)->Result<(),Fault>{
 if name.is_empty()||name.chars().any(char::is_control){Err(invalid("Actor name must be non-empty UTF-8 without control characters"))}else{Ok(())}
}

impl ScheduledActor {
 /// Never block on a service or another Actor while the calling Actor owns
 /// its turn lock. A busy target can still be reported as busy.
 pub(super) fn inspect_actor(&self,state:&State,op:&str,args:&[Value])->Result<Value,String>{
  let (id, trace_flag) = match (op, args) {
   ("trace", [Value::U64(id), Value::Bool(flag)]) => (*id, Some(*flag)),
   (_, [Value::U64(id)]) => (*id, None),
   _ => return Err("invalid sys actor arguments".into()),
  };
  if op=="get_status" && id==self.id {
   let status = if self.is_suspended() { "suspended" } else { self.diagnostic_locked(Some(state),false).status };
   return Ok(Value::Text(status.into()));
  }
  if op=="is_suspended" && id==self.id {return Ok(Value::Bool(self.is_suspended()));}
  if op=="trace" && id==self.id {
   let flag = trace_flag.unwrap_or(false);
   self.set_traced(flag);
   self.env.trace.record(self.id, if flag { "sys_trace_on" } else { "sys_trace_off" }, None);
   return Ok(Value::Bool(flag));
  }
  if op=="get_state_summary" && id==self.id {
   let d = self.diagnostic_locked(Some(state), false);
   return Ok(Value::Text(format!(
    "{{\"id\":{},\"status\":\"{}\",\"suspended\":{},\"traced\":{},\"pending\":{},\"code_version\":{},\"schema_version\":{}}}",
    self.id,
    if self.is_suspended() { "suspended" } else { d.status },
    self.is_suspended(),
    self.is_traced(),
    d.pending.unwrap_or(0),
    d.code_version.unwrap_or(0),
    d.schema_version.unwrap_or(1)
   )));
  }
  let owner=self.owner.upgrade().ok_or("VM stopped")?;
  let actors=owner.actors.try_read().map_err(|_|"Actor directory busy")?;
  let target=owner.directory.get(id).ok_or("unknown Actor")?;
  match op {
   "get_status"=>{
    drop(actors);
    let status = if target.is_suspended() { "suspended" } else { target.diagnostic().status };
    Ok(Value::Text(status.into()))
   }
   "suspend"=>{
    if id==self.id { return Err("an Actor cannot suspend itself".into()); }
    drop(actors);
    target.env.trace.record(id, "sys_suspend", None);
    Ok(Value::Bool(target.suspend_actor()))
   }
   "resume"=>{
    drop(actors);
    target.env.trace.record(id, "sys_resume", None);
    Ok(Value::Bool(target.resume_actor()))
   }
   "is_suspended"=>{drop(actors); Ok(Value::Bool(target.is_suspended()))}
   "trace"=>{
    let flag = trace_flag.unwrap_or(false);
    drop(actors);
    target.set_traced(flag);
    target.env.trace.record(id, if flag { "sys_trace_on" } else { "sys_trace_off" }, None);
    Ok(Value::Bool(flag))
   }
   "get_state_summary"=>{
    drop(actors);
    let d = target.diagnostic();
    Ok(Value::Text(format!(
     "{{\"id\":{},\"status\":\"{}\",\"suspended\":{},\"traced\":{},\"pending\":{},\"code_version\":{},\"schema_version\":{}}}",
     id,
     if target.is_suspended() { "suspended" } else { d.status },
     target.is_suspended(),
     target.is_traced(),
     d.pending.unwrap_or(0),
     d.code_version.unwrap_or(0),
     d.schema_version.unwrap_or(1)
    )))
   }
   "count_children"=>{
    let life=owner.life.try_read().map_err(|_|"Actor directory busy")?;
    let mut total=0u64;let mut active=0u64;
    if let Some(keys)=life.children_by_parent.get(&id){
     total=keys.len() as u64;
     for key in keys{
      if life.children.get(key).is_some_and(|c|c.phase.name()=="ready"){active+=1;}
     }
    }
    Ok(Value::Record(vec![Value::U64(total),Value::U64(active)]))
   }
   "which_children"=>{
    let life=owner.life.try_read().map_err(|_|"Actor directory busy")?;
    let mut children=Vec::new();
    if let Some(keys)=life.children_by_parent.get(&id){
     for &spec in keys{
      if let Some(child)=life.children.get(&spec){
       if children.len()>=celc_mir::sum_layout::max_container_items(){return Err("child listing exceeds container budget".into());}
       children.push(Value::Record(vec![Value::U64(spec),Value::U64(child.current.unwrap_or(0)),Value::Text(child.phase.name().into())]));
      }
     }
    }
    Ok(Value::Vector{capacity:children.len(),elements:children.into()})
   }
   _=>Err("unknown Actor query".into())
  }
 }
}

#[cfg(test)]
mod name_registry_tests {
 use super::*;

 #[test]
 fn sharded_name_registry_preserves_lexicographical_pagination_and_o1_retire() {
  let reg = NameRegistry::default();
  for i in 0..200u64 {
   let name = format!("svc_{:04}", (i * 37) % 200);
   assert!(reg.insert(&name, i % 20, 1));
  }
  assert_eq!(reg.len(), 200);
  // Paginate in chunks of 17 and verify strict global sorted order.
  let mut collected = Vec::new();
  let mut cursor: Option<String> = None;
  loop {
   let page = reg.observer_registered_names(cursor.as_deref(), 17);
   if page.is_empty() { break; }
   cursor = Some(page.last().unwrap().0.clone());
   collected.extend(page);
  }
  assert_eq!(collected.len(), 200);
  for w in collected.windows(2) {
   assert!(w[0].0 < w[1].0, "out of order: {} vs {}", w[0].0, w[1].0);
  }
  // Retire actor 5 -> removes exactly its 10 names.
  reg.retire_actor(5);
  assert_eq!(reg.len(), 190);
  assert!(reg.observer_names_for_actor(5, 16).is_empty());
 }

 #[test]
 fn name_registry_duplicate_exit_and_reregister() {
  let reg = NameRegistry::default();
  assert!(reg.insert("primary", 10, 1));
  assert!(!reg.insert("primary", 20, 1), "duplicate name must be rejected");
  assert_eq!(reg.get("primary"), Some((10, 1)));

  // First retire removes actor 10's name; second retire is a safe no-op (no underflow).
  reg.retire_actor(10);
  assert_eq!(reg.len(), 0);
  assert_eq!(reg.get("primary"), None);
  reg.retire_actor(10);
  assert_eq!(reg.len(), 0);

  // New actor 20 can immediately re-register the name; stale retire of 10 must NOT evict 20.
  assert!(reg.insert("primary", 20, 2));
  assert_eq!(reg.len(), 1);
  reg.retire_actor(10);
  assert_eq!(reg.len(), 1);
  assert_eq!(reg.get("primary"), Some((20, 2)));
 }

 #[test]
 fn idle_reclaim_runs_from_maintain_and_advances_cursor() {
  let source = r#"
actor IdleWorker {
 state { n: u64 = 0; }
 on MakeTable() -> Result<u64, String> {
  return std::table::new(8, 1024);
 }
 on Warm(tid: u64) -> u64 {
  _ = std::table::get(tid, <<1>>);
  state.n += 1;
  return state.n;
 }
}
"#;
  let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
  let catalog = Arc::new(crate::local_actor::Catalog::compile(&ast, Arc::new(CodeImage::new(1, [0; 32], 1, ()))).unwrap());
  let vm = Vm::new(2, 128).unwrap();
  let service = Service::attach_local(&vm, Config { max_actors: 128, ..Default::default() }, catalog.clone(), 8, None).unwrap();
  let plan = catalog.plans()["IdleWorker"].clone();

  // Create one shared ETS table and warm cached_table on all 80 actors via real handler calls.
  let make_h = &plan.contract().handlers[0];
  let warm_id = plan.contract().handlers[1].id;
  let creator = service.spawn(plan.clone(), catalog.image(), 8).unwrap();
  let wire = creator.try_call(make_h.id, vec![]).unwrap().receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
  let tid = match celc_actor::nested_contract::decode_typed(make_h.output.as_ref().unwrap(), &wire).unwrap() {
   Value::Ok(inner) => match *inner { Value::U64(id) => id, other => panic!("unexpected inner: {other:?}") },
   other => panic!("unexpected MakeTable result: {other:?}"),
  };
  let table_slot = service.owner.concurrent.clone_table_slot(tid).expect("real TableSlot for created table");
  let mut actors = Vec::new();
  for _ in 0..80 {
   let a = service.spawn(plan.clone(), catalog.image(), 8).unwrap();
   let call = a.try_call(warm_id, vec![Value::U64(tid)]).unwrap();
   call.receiver().recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
   actors.push(a);
  }
  // Mark actor[0] as busy (scheduled = true) FIRST so no background tick can reclaim it,
  // then populate cached_table on all 80 actors and reset cursor/cadence.
  {
   let mut st = lock(&actors[0].state);
   st.scheduled = true;
   st.cached_table = Some(Arc::clone(&table_slot));
  }
  for a in &actors[1..] {
   lock(&a.state).cached_table = Some(Arc::clone(&table_slot));
  }
  service.owner.idle_reclaim_cursor.store(0, Ordering::Relaxed);
  service.owner.idle_reclaim_ticks.store(0, Ordering::Relaxed);

  // Drive real Service::maintain() until the first 64-actor page is scanned.
  for _ in 0..16 {
   service.maintain();
   if service.owner.idle_reclaim_cursor.load(Ordering::Relaxed) > 0 {
    break;
   }
  }
  let cursor_after_first = service.owner.idle_reclaim_cursor.load(Ordering::Relaxed);
  assert!(cursor_after_first > 0, "expected cursor to advance after first 64-actor page");
  assert!(lock(&actors[0].state).cached_table.is_some(), "busy actor cache must NOT be reclaimed");
  let cleared_first_page = actors[1..].iter().filter(|a| lock(&a.state).cached_table.is_none()).count();
  assert!(cleared_first_page >= 62, "page 1 of 64 must reclaim at least 62 idle actors, got {cleared_first_page}");

  // Advance through another full cadence window -> remaining idle actors must be reclaimed,
  // while busy actor[0] remains untouched.
  for _ in 0..16 {
   service.maintain();
  }
  for a in &actors[1..] {
   assert!(lock(&a.state).cached_table.is_none(), "every idle actor must have cached_table reclaimed");
  }
  assert!(lock(&actors[0].state).cached_table.is_some(), "busy actor cache must still remain intact");

  // Once actor[0] becomes idle, wrapping around the directory reclaims its cache too.
  lock(&actors[0].state).scheduled = false;
  for _ in 0..48 {
   service.maintain();
  }
  assert!(lock(&actors[0].state).cached_table.is_none(), "previously busy actor must be reclaimed once idle");

  drop(actors);
  drop(creator);
 }

 #[test]
 fn mass_exit_cleans_reverse_indices_and_retires_pg() {
  let source = "actor PoolWorker { state { id: u64 = 0; } on Ping() -> u64 { return state.id; } }";
  let ast = celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
  let catalog = Arc::new(crate::local_actor::Catalog::compile(&ast, Arc::new(CodeImage::new(1, [0; 32], 1, ()))).unwrap());
  let vm = Vm::new(2, 64).unwrap();
  let service = Service::attach_local(&vm, Config { max_actors: 64, ..Default::default() }, catalog.clone(), 8, None).unwrap();
  let plan = catalog.plans()["PoolWorker"].clone();
  let actor_type = plan.contract().actor_type_id;

  let observer = service.spawn(plan.clone(), catalog.image(), 8).unwrap();
  let owner = &service.owner;
  owner.pg.run(owner, observer.id(), "start", &[Value::Atom("mass_scope".into())]).unwrap();

  let mut workers = Vec::new();
  let mut monitor_ids = Vec::new();
  for i in 0..20usize {
   let w = service.spawn(plan.clone(), catalog.image(), 8).unwrap();
   assert!(owner.names.insert(&format!("worker_{i}"), w.id(), actor_type));
   owner
    .pg
    .run(
     owner,
     w.id(),
     "join",
     &[
      Value::Atom("mass_scope".into()),
      Value::Text("pool".into()),
      Value::Vector { capacity: 1, elements: vec![Value::U64(w.id())].into() },
     ],
    )
    .unwrap();
   w.mark_pg();
   let mon = owner.monitor(observer.id(), w.id(), actor_type).unwrap();
   monitor_ids.push(mon);
   assert!(owner.link(observer.id(), w.id(), actor_type, false).unwrap());
   workers.push(w);
  }

  assert_eq!(owner.names.len(), 20);
  // Stop all 20 workers and drain exits through real `reap_stopped` -> `drain_exits`.
  for w in &workers {
   w.stop_with_reason(ExitReason::Normal);
  }
  owner.reap_stopped();

  // 1) All registered names retired.
  assert_eq!(owner.names.len(), 0);

  // 2) All pg memberships retired off-lock before DOWN delivery.
  let members = owner
   .pg
   .run(owner, observer.id(), "local_members", &[Value::Atom("mass_scope".into()), Value::Text("pool".into())])
   .unwrap();
  match members {
   Value::Vector { elements, .. } => assert!(elements.is_empty(), "pg members leaked: {elements:?}"),
   other => panic!("unexpected pg response: {other:?}"),
  }

  // 3) All links and reverse link indices cleaned; all 20 monitors received Normal DOWN.
  let life = owner.read_life();
  assert!(life.links.is_empty(), "links leaked: {}", life.links.len());
  assert!(life.links_by_actor.is_empty(), "links_by_actor leaked: {}", life.links_by_actor.len());
  for mon_id in &monitor_ids {
   let mon = life.monitors.get(mon_id).expect("monitor entry must exist for observer");
   assert_eq!(mon.event, Some(ExitReason::Normal));
  }
  drop(life);

  // Observer exits too -> observer's monitors & reverse target indices are completely purged.
  observer.stop_with_reason(ExitReason::Normal);
  owner.reap_stopped();
  let life = owner.read_life();
  assert!(life.monitors.is_empty(), "monitors leaked: {}", life.monitors.len());
  assert!(life.monitors_by_observer.is_empty(), "monitors_by_observer leaked");
  assert!(life.monitors_by_target.is_empty(), "monitors_by_target leaked");
 }

}
