//! Startup turns and delayed restart admission. All callbacks execute on the
//! existing scheduler; maintenance only polls receipts and monotonic deadlines.
use super::*;
use std::sync::mpsc::TryRecvError;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Phase{Starting,Ready,Backoff,Stopped,Failed}
impl Phase{pub(super) fn name(self)->&'static str{match self{Self::Starting=>"starting",Self::Ready=>"ready",Self::Backoff=>"backoff",Self::Stopped=>"stopped",Self::Failed=>"failed"}}}
#[derive(Clone)]
pub(super) struct StartupSpec{pub handler:u32,pub arguments:Vec<Value>,pub timeout:Duration}
pub(super) struct StartRun{pub spec:u64,pub call:Mutex<Call>,pub context:Options,pub budget:Option<Arc<crate::owned_async::SharedBudget>>,pub deadline:Instant,pub shape:ValueShape}
pub(super) struct RestartBatch{pub replace:Vec<u64>,pub at:Instant,pub context:Options}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) struct Backoff{initial:u64,max:u64,jitter:u64,reset:Duration}
pub(super) fn remaining_ms(at:Instant)->u64{at.saturating_duration_since(Instant::now()).as_millis().min(u128::from(u64::MAX)) as u64}
pub(super) fn context_error(options:&Options)->Option<Fault>{
 if options.deadline.is_some_and(|at|Instant::now()>=at){Some(Fault::DeadlineExceeded)}
 else{options.shared.as_ref().and_then(|shared|shared.failure())}
}
pub(super) fn inherit_context(mut options:Options,previous:Option<&Options>)->Options{
 options.cancel=None;
 if options.shared.is_none(){options.shared=previous.and_then(|previous|previous.shared.clone()).or_else(||Some(Arc::new(crate::owned_async::SharedBudget::new(options.max_output_bytes))));}
 options
}
/// A service-owned child restarts under its supervisor, not the failed
/// business request. Finite caller-owned supervision keeps its old bounds.
pub(super) fn exit_context(options:Options,previous:&Options)->Options{
 if previous.shared.as_ref().is_some_and(|budget|budget.is_control()){let mut context=previous.clone();context.cancel=None;context}
 else{inherit_context(options,Some(previous))}
}
/// Supervision installed by a service Actor's own initializer belongs to
/// that Actor lifetime. Nested business calls cannot acquire this context.
pub(super) fn supervision_context(life:&Lifecycle,parent:u64,options:Options)->Options{
 if let (Some(budget),Some(run))=(&options.shared,life.starts.get(&parent)){
  if budget.is_startup()&&run.budget.as_ref().is_some_and(|startup|Arc::ptr_eq(startup,budget)){let mut context=run.context.clone();context.cancel=None;return context;}
 }
 options
}
pub(super) fn validate_arguments(life:&Lifecycle,start:Option<&StartupSpec>)->Result<(),Fault>{
 let bytes=|start:&StartupSpec|start.arguments.iter().try_fold(0usize,|sum,value|sum.checked_add(crate::eval::logical_value_bytes(value)?).ok_or_else(||invalid("startup argument size overflow")));
 if let Some(start)=start{
  let size=bytes(start)?;
  let _total=life.children.values().filter_map(|child|child.start.as_ref()).try_fold(size,|sum,start|sum.checked_add(bytes(start)?).ok_or_else(||invalid("startup argument size overflow")))?;
 }Ok(())
}
impl Owner{
 pub(crate) fn configure_backoff(&self,parent:u64,initial:u64,max:u64,jitter:u64,reset:u64)->Result<(),Fault>{
  if max<initial||jitter>50||reset==0||(initial==0&&max!=0){return Err(invalid("invalid backoff: max >= initial, jitter 0..50, reset >= 1 ms"));}
  let actors=self.read_actors();if !active(self,&actors,parent){return Err(Fault::Cancelled);}
  let mut life=self.write_life();
  let config=Backoff{initial,max,jitter,reset:Duration::from_millis(reset)};
  let old=life.groups.get(&parent).ok_or_else(||invalid("configure supervision before its backoff"))?.backoff;
  if let Some(old)=old{return if old==config{Ok(())}else{Err(invalid("backoff is fixed for the parent lifetime"))};}
  if life.has_children_for(parent){return Err(invalid("configure backoff before adding children"));}
  life.groups.get_mut(&parent).unwrap().backoff=Some(config);Ok(())
 }
 pub(crate) fn supervise_start(&self,parent:u64,plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,policy:RestartPolicy,limit:u64,window:u64,handler:u32,arguments:Vec<Value>,timeout:u64,context:Options)->Result<u64,Fault>{
  if timeout==0{return Err(invalid("startup timeout must be positive"));}
  let signature=plan.contract().handlers.iter().find(|entry|entry.id==handler).ok_or_else(||invalid("unknown startup Handler"))?;
  if signature.output!=Some(ValueShape::Result(Box::new(ValueShape::Bool),Box::new(ValueShape::HeapText))){return Err(invalid("startup Handler must return Result<bool,String>"));}
  self.supervise_inner(parent,plan,image,capacity,policy,limit,window,context,Some(StartupSpec{handler,arguments,timeout:Duration::from_millis(timeout)}))
 }
 pub(crate) fn child_info(&self,parent:u64,id:u64,actor_type:u128)->Result<Value,Fault>{
  let life=self.read_life();let child=life.children.get(&id).filter(|child|child.parent==parent&&child.actor_type==actor_type).ok_or_else(||invalid("unknown ChildRef or different owner/type"))?;
  let retry=if child.phase==Phase::Backoff{life.pending.get(&parent).map_or(0,|batch|remaining_ms(batch.at))}else{0};
  Ok(Value::Record(vec![Value::Text(child.phase.name().into()),Value::U64(child.failures),Value::U64(retry),Value::Text(child.last_error.clone())]))
 }
 pub(crate) fn poll_child_ready(&self,parent:u64,id:u64,actor_type:u128)->Result<Result<Option<u64>,String>,Fault>{
  let _actors=self.read_actors();let life=self.read_life();let child=life.children.get(&id).filter(|child|child.parent==parent&&child.actor_type==actor_type).ok_or_else(||invalid("unknown ChildRef or different owner/type"))?;
  if let Some(id)=child.current.filter(|id|self.directory.get(*id).is_some_and(|actor|actor.is_ready())){return Ok(Ok(Some(id)));}
  if matches!(child.phase,Phase::Failed|Phase::Stopped){return Ok(Err(if child.last_error.is_empty(){format!("child is {}",child.phase.name())}else{child.last_error.clone()}));}
  Ok(Ok(None))
 }
 pub(crate) fn cancel_lifecycle_request(&self,budget:&Arc<crate::owned_async::SharedBudget>){
  let _actors=self.read_actors();let mut life=self.write_life();let matches=|options:&Options|options.shared.as_ref().is_some_and(|current|Arc::ptr_eq(current,budget));
  let parents=life.pending.iter().filter(|(_,batch)|matches(&batch.context)).map(|(parent,_)|*parent).collect::<Vec<_>>();
  for parent in parents{if let Some(batch)=life.pending.remove(&parent){mark_failed(&mut life,&batch.replace,"restart canceled by request");}}
  let ids=life.starts.iter().filter(|(_,run)|matches(&run.context)).map(|(id,_)|*id).collect::<Vec<_>>();
  for id in ids{if let Some(actor)=self.directory.get(id){actor.stop_with_reason(ExitReason::Shutdown);}}
  if budget.is_scoped_work(){
   let keys=life.children.iter().filter(|(_,child)|matches(&child.context)).map(|(key,_)|*key).collect::<Vec<_>>();
   for key in keys{if let Some(child)=life.remove_child(key){if let Some(actor)=child.current.and_then(|id|self.directory.get(id)){actor.stop_with_reason(ExitReason::Shutdown);}}}
   let live=life.children.keys().copied().collect::<HashSet<_>>();
   for batch in life.pending.values_mut(){batch.replace.retain(|key|live.contains(key));}
   life.pending.retain(|_,batch|!batch.replace.is_empty());
  }
 }
}
pub(super) fn launch(owner:&Owner,_actors:&ActorsState,life:&mut Lifecycle,key:u64){
 if !life.retiring.is_empty(){
  life.deferred_starts.insert(key);
  return;
 }
 life.deferred_starts.remove(&key);
 let child=&life.children[&key];let Some(start)=&child.start else{return;};let id=child.current.unwrap();let context=child.context.clone();
 let deadline=context.deadline.map_or(Instant::now()+start.timeout,|at|at.min(Instant::now()+start.timeout));
 let mut options=context.clone();options.cancel=None;options.deadline=Some(deadline);
 let budget=context.shared.as_ref().filter(|budget|budget.is_control()).map(|budget|budget.fork_startup());
 if let Some(budget)=&budget{options.shared=Some(Arc::clone(budget));}
 let shape=child.plan.contract().handlers.iter().find(|entry|entry.id==start.handler).and_then(|entry|entry.output.clone()).unwrap();
 let Some(actor)=owner.directory.get(id) else{return;};let call=actor.try_startup(start.handler,start.arguments.clone(),options);
 match call{
  Ok(call)=>{life.starts.insert(id,StartRun{spec:key,call:Mutex::new(call),context,budget,deadline,shape});},
  Err(error)=>{let message=format!("startup admission: {:?}",error.fault);mark_failed(life,&[key],&message);life.exit_contexts.insert(id,context);actor.stop_with_reason(ExitReason::failed(message));},
 }
}
pub(super) fn poll_starts(owner:&Owner,life:&mut Lifecycle,reports:&mut Vec<crate::async_actor::CallReport>){
 let ids=life.starts.keys().copied().collect::<Vec<_>>();
 for id in ids{
  let run=&life.starts[&id];
  let reply={let call=lock(&run.call);match call.receiver().try_recv(){
   Ok(reply)=>Some(reply),Err(TryRecvError::Disconnected)=>Some(Err(Fault::Cancelled)),Err(TryRecvError::Empty)=>{
    if context_error(&run.context).is_some()||Instant::now()>=run.deadline{call.cancel();Some(Err(if context_error(&run.context).is_some(){context_error(&run.context).unwrap()}else{Fault::DeadlineExceeded}))}else{None}
   },
  }};
  let Some(reply)=reply else{continue;};let run=life.starts.remove(&id).unwrap();reports.push(run.call.into_inner().unwrap_or_else(|e|e.into_inner()).report());
  if let Some(budget)=&run.budget{life.finished_budgets.push(Arc::clone(budget));}
  if !life.children.contains_key(&run.spec){continue;}
  let exit=owner.directory.get(id).and_then(|actor|actor.exit_reason());
  if exit==Some(ExitReason::Normal){life.exit_contexts.insert(id,run.context);continue;}
  if life.children[&run.spec].phase==Phase::Stopped||exit==Some(ExitReason::Stopped){continue;}
  let result=reply.and_then(|wire|celc_actor::nested_contract::decode_typed(&run.shape,&wire).map_err(|error|invalid(error.0)));
  let outcome=match result{
   Ok(Value::Ok(value)) if *value==Value::Bool(true)=>if let Some(error)=context_error(&run.context){Err((format!("startup canceled: {error:?}"),true))}else{Ok(())},
   Ok(Value::Err(error))=>Err((format!("startup rejected: {error:?}"),false)),
   Ok(_)=>Err(("startup must return Ok(true)".into(),false)),
   Err(fault)=>{
    let controlled=context_error(&run.context).is_some()||matches!(fault,Fault::Cancelled|Fault::DepthExceeded|Fault::MemoryExceeded|Fault::OutputExceeded);
    Err((format!("startup failed: {fault:?}"),controlled))
   },
  };
  match outcome{
   Ok(())=>if let Some(actor)=owner.directory.get(id){if actor.finish_startup(){let child=life.children.get_mut(&run.spec).unwrap();child.phase=Phase::Ready;child.last_error.clear();}},
   Err((message,controlled))=>{
    mark_failed(life,&[run.spec],&message);
    let cause=owner.directory.get(id).and_then(|actor|actor.exit_context()).filter(|context|match (&context.shared,&run.context.shared){(Some(a),Some(b))=>!Arc::ptr_eq(a,b),(None,None)=>false,_=>true}).unwrap_or(run.context);
    life.exit_contexts.insert(id,cause);
    if let Some(actor)=owner.directory.get(id){actor.stop_with_reason(if controlled{ExitReason::Shutdown}else{ExitReason::failed(message)});}
   },
  }
 }
}
fn mark_failed(life:&mut Lifecycle,keys:&[u64],message:&str){for key in keys{if let Some(child)=life.children.get_mut(key){child.phase=Phase::Failed;child.last_error=message.chars().take(512).collect();}}}
pub(super) fn retry_at(life:&mut Lifecycle,parent:u64)->Instant{
 let now=Instant::now();let Some(group)=life.groups.get_mut(&parent) else{return now;};
 let backoff=group.backoff.unwrap_or(Backoff{initial:0,max:0,jitter:0,reset:Duration::from_secs(30)});
 if group.stable_since.is_some_and(|at|now.saturating_duration_since(at)>=backoff.reset){group.failures=0;}
 group.failures=group.failures.saturating_add(1);group.stable_since=None;
 let base=backoff.initial.saturating_mul(1u64.checked_shl(group.failures.saturating_sub(1).min(63)).unwrap_or(u64::MAX)).min(backoff.max);
 let spread=base.saturating_mul(backoff.jitter)/100;
 // Non-cryptographic retry jitter; it carries no identity/authentication role.
 let mut seed=(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64)^parent^u64::from(group.failures);
 seed^=seed>>30;seed=seed.wrapping_mul(0xbf58476d1ce4e5b9);seed^=seed>>27;
 let delay=base.saturating_sub(spread).saturating_add(seed%(spread.saturating_mul(2)+1)).min(backoff.max);
 now+Duration::from_millis(delay)
}
pub(super) fn process_due(owner:&Owner,actors:&ActorsState,life:&mut Lifecycle,retired:&mut Vec<Arc<ScheduledActor>>){
 if !life.retiring.is_empty(){return;}
 let due=life.pending.iter().filter(|(_,batch)|Instant::now()>=batch.at||context_error(&batch.context).is_some()).map(|(parent,_)|*parent).collect::<Vec<_>>();
 for parent in due{
  let mut batch=life.pending.remove(&parent).unwrap();batch.replace.retain(|key|life.children.contains_key(key));
  if !active(owner,actors,parent)||batch.replace.is_empty(){continue;}
  if let Some(error)=context_error(&batch.context){mark_failed(life,&batch.replace,&format!("restart canceled: {error:?}"));continue;}
  if let Err(error)=check_restart_budget(life,parent,&batch.replace,Instant::now()).and_then(|()|if owner.directory.len()+batch.replace.len()>owner.config.max_actors{Err(invalid("supervisor replacement capacity reached"))}else{Ok(())}){fail_parent(owner,parent,error);continue;}
  let mut staged=Vec::new();let mut failure=None;
  for key in &batch.replace{
   let child=&life.children[key];
   match owner.build_actor(Arc::clone(&child.plan),Arc::clone(&child.image),child.capacity,true,true){Ok(actor)=>{if child.start.is_some(){actor.gate_startup();}staged.push((*key,actor));},Err(error)=>{failure=Some(invalid(format!("supervisor restart: {error:?}")));break;}}
  }
  if let Some(error)=failure{retired.extend(staged.into_iter().map(|(_,actor)|actor));fail_parent(owner,parent,error);continue;}
  if !active(owner,actors,parent){retired.extend(staged.into_iter().map(|(_,actor)|actor));continue;}
  let now=Instant::now();let count=staged.len();let mut initializing=Vec::new();
  for (key,actor) in staged{
   life.set_child_current(key,Some(actor.id));
   let has_start={
    let child=life.children.get_mut(&key).unwrap();
    child.history.push_back(now);child.context=exit_context(batch.context.clone(),&child.context);child.context.cancel=None;
    let has_start=child.start.is_some();
    child.phase=if has_start{Phase::Starting}else{Phase::Ready};
    has_start
   };
   if has_start{initializing.push(key);life.deferred_starts.insert(key);}
   actor.mark_lifecycle();owner.publish_actor(&actor);
  }
  if let Some(group)=life.groups.get_mut(&parent){group.history.extend(std::iter::repeat_n(now,count));}
  life.restarts=life.restarts.saturating_add(count as u64);life.restart_batches=life.restart_batches.saturating_add(1);
  for key in initializing{launch(owner,actors,life,key);}
 }
}
pub(super) fn update_stability(life:&mut Lifecycle){
 for (parent,group) in &mut life.groups{
  let has_unsettled=life.children_by_parent.get(parent).is_some_and(|keys|{
   keys.iter().any(|key|life.children.get(key).is_some_and(|child|{
    matches!(child.phase,Phase::Starting|Phase::Backoff)||child.phase==Phase::Failed&&child.policy!=RestartPolicy::Temporary
   }))
  });
  let settled=!life.pending.contains_key(parent)&&!has_unsettled;
  if settled{if group.stable_since.is_none(){group.stable_since=Some(Instant::now());}}else{group.stable_since=None;}
 }
}
