//! Quiescent process-local group cutover. All fallible migrations precede
//! the first swap; every execution lock and the admission lock stay held.
use super::*;
use crate::local_actor::{Handle,ShellPublication};
impl Owner{
 pub(crate) fn pause_shell_migration(&self,update:&ShellPublication){
  self.gate.set_shell_migration(update.migrations.keys().copied().collect());
 }
 pub(crate) fn resume_shell_migration(&self,update:&ShellPublication){
  if update.migrations.is_empty(){return;}
  self.gate.set_shell_migration(Default::default());
  let actors=self.directory.snapshot_values().into_iter().filter(|actor|update.migrations.contains_key(&actor.actor_type)).collect::<Vec<_>>();
  for actor in actors{
   let mut state=lock(&actor.state);
   if state.wait.is_none()&&(state.core.pending()!=0||!unsafe{actor.direct_inbox.is_empty_consumer()}){actor.schedule(&mut state);}
  }
 }
 /// The local driver serializes this with every operation that uses its
 /// catalog. Freeze member and supervisor records while validating and
 /// publishing the new plans. An ABI change stages all state stores before
 /// changing any live code. The queues and Ref inbox stay with the owners.
 pub(crate) fn poll_shell_catalog(&self,local:&Handle,update:&ShellPublication)->Result<bool,Fault>{
  update.check_deadline()?;
  let _gate=self.gate.admit(false)?;
  let owner=self.write_actors();
  let mut life=self.write_life();
  if owner.closed||self.scheduler.is_stopped(){return Err(Fault::Cancelled);}
  // A canceled Shell submission can still be retiring its scoped workers.
  // Keep their operation signatures installed until those workers close.
  let all_actors=self.directory.snapshot_entries_sorted();
  if update.expected.plans().iter().filter(|(name,_)|celc_actor::select::is_shell_task(name))
   .any(|(_,plan)|all_actors.iter().any(|(_,actor)|actor.actor_type==plan.contract().actor_type_id&&!actor.closed_atomic.load(Ordering::Acquire))){
   return Ok(false);
  }
  let next=&update.next;
  let plans=next.plans().iter().filter(|(name,_)|!celc_actor::select::is_shell_task(name))
   .map(|(name,plan)|(plan.contract().actor_type_id,(name,plan))).collect::<BTreeMap<_,_>>();
  let actors=all_actors.into_iter().filter_map(|(_,actor)|plans.get(&actor.actor_type).map(|(name,plan)|(actor,*name,Arc::clone(plan))))
   .collect::<Vec<_>>();
  let mut states=Vec::with_capacity(actors.len());
  for (actor,name,plan) in &actors{
   let mut state=match actor.state.try_lock(){
    Ok(state)=>state,
    Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
    Err(std::sync::TryLockError::WouldBlock)=>return Ok(false),
   };
   if !state.closed&&!state.stopping&&update.migrations.contains_key(&plan.contract().actor_type_id){
    if !actor.fold_directs_if_ready(&mut state){return Ok(false);}
    if !unsafe{actor.direct_inbox.is_empty_consumer()}{return Ok(false);}
    state.core.flush_hot_state();
   }
   states.push((state,*name,plan));
  }
  if states.iter().any(|(state,_,plan)|!state.closed&&!state.stopping
   &&update.migrations.contains_key(&plan.contract().actor_type_id)
   &&(!state.core.at_handler_boundary()||state.wait.is_some()||state.effect.is_some())){return Ok(false);}
  local.publish_shell_catalog(update,||{
   update.check_deadline()?;
   let mut replacements=Vec::with_capacity(states.len());let mut bytes=0usize;
   let mut budget=crate::eval::Options{max_depth:self.config.frame.max_depth,
    max_memory_bytes:self.config.frame.max_memory_bytes,max_output_bytes:0,deadline:Some(update.deadline),cancel:update.cancel.clone()};
   for(state,name,plan)in &states{
    let mut replacement=None;
    if !state.closed&&!state.stopping{
     let image=next.actor_image(name);
     if let Some(migration)=update.migrations.get(&plan.contract().actor_type_id){
      let prepared=state.core.prepare_state_migration(Arc::clone(plan),image,|wire|
       migration.apply(state.core.contract(),plan.contract(),wire,&mut budget));
      update.check_deadline()?;
      let prepared=prepared?;
      bytes=bytes.checked_add(prepared.bytes).ok_or(Fault::MemoryExceeded)?;
      let _ = bytes;
      replacement=Some(prepared);
     }else{state.core.check_shell_plan(plan,&image)?;}
    }
    replacements.push(replacement);
   }
   update.check_deadline()?;
   for((state,_,plan),replacement)in states.iter_mut().zip(replacements){
    if let Some(replacement)=replacement{state.core.swap_replacement(replacement);}
    else if !state.closed&&!state.stopping{state.core.install_shell_plan(Arc::clone(plan));}
   }
   life.install_shell_children(&plans,next);
   Ok(())
  })?;
  Ok(true)
 }
}
impl Service{
 /// Authenticate the catalog/image before calling. Admission and in-flight
 /// effects are fenced while all Actor replacements are staged.
 pub fn upgrade_catalog_when_idle(&self,expected:&Arc<crate::local_actor::Catalog>,next:Arc<crate::local_actor::Catalog>)->Result<Vec<(u64,u64)>,Fault>{
  let migrations=expected.prepare_publication(&next)?;
  let carry_mailbox=!migrations.is_empty();
  let _gate=self.owner.gate.admit(false)?;
  let image=next.image();
  let owner=self.owner.write_actors();
  let mut life=self.owner.write_life();
  if owner.closed||self.owner.scheduler.is_stopped(){return Err(Fault::Cancelled);}
  if self.io_stats().is_some_and(|stats|stats.inflight!=0){return Err(invalid("group I/O resources are still draining"));}
  let children=life.upgraded_children(&next)?;
  let local=lock(&self.owner.local).as_ref().map(|driver|driver.handle()).ok_or_else(||invalid("local Actor driver is missing"))?;
  if !local.quiescent(){return Err(invalid("local Actor effects are still draining"));}
  let actors=self.owner.directory.snapshot_entries_sorted().into_iter().map(|(_,a)|a).collect::<Vec<_>>();
  let mut guards=Vec::with_capacity(actors.len());
  for actor in &actors{
   let mut state=match actor.state.try_lock(){
    Ok(state)=>state,
    Err(std::sync::TryLockError::Poisoned(error))=>error.into_inner(),
    Err(std::sync::TryLockError::WouldBlock)=>return Err(invalid("group Actor execution lock busy")),
   };
   if !unsafe{actor.direct_inbox.is_empty_consumer()}{
    if !carry_mailbox{return Err(invalid("group Actor direct mailbox is not drained"));}
    if !actor.fold_directs_if_ready(&mut state)||!unsafe{actor.direct_inbox.is_empty_consumer()}{return Err(invalid("group Actor direct mailbox is not drained"));}
   }
   state.core.flush_hot_state();
   guards.push(state);
  }
  let mut prepared=Vec::with_capacity(actors.len());let mut revisions=Vec::with_capacity(actors.len());let mut bytes=0usize;
  let deadline=Instant::now().checked_add(self.owner.config.await_timeout).ok_or(Fault::DeadlineExceeded)?;
  let mut budget=crate::eval::Options{max_depth:self.owner.config.frame.max_depth,
   max_memory_bytes:self.owner.config.frame.max_memory_bytes,max_output_bytes:0,deadline:Some(deadline),..Default::default()};
  for(actor,state)in actors.iter().zip(&guards){
   if state.closed||state.stopping||!state.ready||state.wait.is_some()||state.effect.is_some(){return Err(invalid("group Actor is not quiescent"));}
   let plan=next.plans().values().find(|plan|plan.contract().actor_type_id==actor.actor_type).ok_or_else(||invalid("group Actor type missing from new catalog"))?;
   let migration=migrations.get(&actor.actor_type).map(|migration|(migration,&mut budget));
   let replacement=state.core.prepare_replacement(Arc::clone(plan),Arc::clone(&image),carry_mailbox,migration);
   if Instant::now()>=deadline{return Err(Fault::DeadlineExceeded);}
   let replacement=replacement?;
   bytes=bytes.checked_add(replacement.bytes).ok_or(Fault::MemoryExceeded)?;
   let _ = bytes;
   revisions.push((actor.id,replacement.revision));prepared.push(replacement);
  }
  let retired=local.with_catalog_update(expected,next,||{
   let retired=guards.iter_mut().zip(prepared).map(|(state,replacement)|state.core.swap_replacement(replacement)).collect::<Vec<_>>();
   let children=life.install_children(children,image);Ok((retired,children))
  })?;
  drop(guards);drop(life);drop(owner);drop(retired);Ok(revisions)
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::time::{Duration,Instant};
 fn shell_catalog(version:u32,fail_migration:bool)->Arc<crate::local_actor::Catalog>{
  let (field,bias)=if version==1{("","")}else{(", bonus:i64=2"," + state.bonus")};
  let migration=if fail_migration{r#"code_change(1, old) ->
    if old.total < 10 -> Ok(State { total: old.total, bonus: 2 }); _ -> Err("migration rejected") end."#}else{""};
  let source=format!(r#"
   actor Worker version {version} {{
    state {{ total: i64 = 0 {field} }}
    Add(n: i64) -> i64 {{ state.total += n {bias}; state.total }}
    Hold(token: Ref) -> i64 {{
     amount = receive token, Worker::Signal of value -> value; Err(reason) -> -1 after 10000 -> -2 end;
     state.total += amount;
     state.total
    }}
    Signal(n: i64) -> i64 {{ n }}
    {migration}
   }}
   actor Release {{
    Open(worker: ActorRef<Worker>, token: Ref) {{ post(worker, token, Worker::Signal(20)); }}
   }}
  "#);
  let prepared=celc_actor::local_actor::prepare_shell_session(&celc_parser::parse(&source).unwrap()).unwrap();
  Arc::new(crate::local_actor::Catalog::compile_shell(&prepared,Arc::new(CodeImage::new(1,[0;32],1,()))).unwrap())
 }
 fn await_condition(check:impl Fn()->bool){
  let until=Instant::now()+Duration::from_secs(3);
  while !check(){assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(2));}
 }
 #[derive(Clone,Copy)]
 enum QueuedOutcome{Applied,TimedOut,MigrationFailed}
 fn queued_state_update(expected:QueuedOutcome){
  let old=shell_catalog(1,false);let next=shell_catalog(2,matches!(expected,QueuedOutcome::MigrationFailed));
  let mut vm=Vm::new(1,32).unwrap();
  let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},Arc::clone(&old),8,None).unwrap();
  let spawn=|name|service.spawn(Arc::clone(&old.plans()[name]),old.actor_image(name),8).unwrap();
  let first=spawn("Worker");let second=spawn("Worker");let release=spawn("Release");
  let reference=cel_mailbox::Reference::fresh().unwrap();
  let token=Value::Record(reference.parts().into_iter().map(Value::U64).collect());
  let running=first.try_call(2,vec![token.clone()]).unwrap();
  await_condition(||lock(&first.state).wait.is_some());
  let queued=first.try_call(1,vec![Value::I64(20)]).unwrap();
  let open=||{
   let target=Value::Record(vec![Value::U64(service.domain()),Value::U64(first.id())]);
   release.try_call(1,vec![target,token.clone()]).unwrap().receiver()
    .recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
  };
  let applied=matches!(expected,QueuedOutcome::Applied);
  std::thread::scope(|scope|{
   let wait=if matches!(expected,QueuedOutcome::TimedOut){Duration::from_millis(300)}else{Duration::from_secs(5)};
   let publisher=&service;
   let update=scope.spawn(move||publisher.install_shell_catalog(next,1024,Instant::now()+wait,None));
   await_condition(||service.owner.gate.pauses_shell_type(first.actor_type));
   let peer=second.try_call(1,vec![Value::I64(1)]).unwrap();
   assert!(matches!(peer.receiver().recv_timeout(Duration::from_millis(25)),Err(mpsc::RecvTimeoutError::Timeout)));
   match expected{
    QueuedOutcome::TimedOut=>{
     assert_eq!(update.join().unwrap(),Err(Fault::DeadlineExceeded));
     assert!(matches!(running.receiver().try_recv(),Err(mpsc::TryRecvError::Empty)));
     open();
    }
    QueuedOutcome::Applied=>{
     open();assert_eq!(update.join().unwrap(),Ok(()));
    }
    QueuedOutcome::MigrationFailed=>{
     open();assert!(matches!(update.join().unwrap(),Err(Fault::InvalidPlan(message)) if message.contains("migration rejected")));
    }
   }
   assert_eq!(peer.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),cel_schema::Value::I64(if applied{3}else{1}));
  });
  assert_eq!(running.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),cel_schema::Value::I64(20));
  assert_eq!(queued.receiver().recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),cel_schema::Value::I64(if applied{42}else{40}));
  assert_eq!(lock(&first.state).core.contract().version,if applied{2}else{1});
  service.shutdown();vm.shutdown();
 }
 #[test]
 fn shell_queued_migration_waits_at_each_boundary_and_keeps_mailbox_order(){queued_state_update(QueuedOutcome::Applied);}
 #[test]
 fn shell_queued_migration_timeout_releases_paused_actors_without_changes(){queued_state_update(QueuedOutcome::TimedOut);}
 #[test]
 fn shell_queued_migration_failure_resumes_old_code_and_mailboxes(){queued_state_update(QueuedOutcome::MigrationFailed);}
 fn catalog(version:u32)->Arc<crate::local_actor::Catalog>{
  let bump=if version==1{0}else{100};
  let source=format!("actor Counter{{state{{total:i64=0}} on Add(value:i64)->i64{{state.total+=value+{bump};return state.total;}} async on Hold()->i64{{await std::time::sleep_ms(60000);return state.total;}}}}");
  let prepared=celc_actor::local_actor::prepare(&celc_parser::parse(&source).unwrap()).unwrap();
  Arc::new(crate::local_actor::Catalog::compile(&prepared,Arc::new(CodeImage::new(version as u64,[version as u8;32],version,()))).unwrap())
 }
 #[test]
 fn signed_group_publication_rejects_busy_members_without_changing_any_actor(){
  let old=catalog(1);let image=old.image();let pin=Arc::downgrade(&image);
  let mut vm=Vm::new(1,32).unwrap();let service=Service::attach_local(&vm,Config{max_actors:8,..Default::default()},Arc::clone(&old),8,None).unwrap();
  let first=service.spawn(Arc::clone(&old.plans()["Counter"]),Arc::clone(&image),8).unwrap();
  let second=service.spawn(Arc::clone(&old.plans()["Counter"]),image,8).unwrap();
  let child=service.owner.supervise(first.id(),Arc::clone(&old.plans()["Counter"]),old.image(),8,RestartPolicy::Temporary,3,1000,Options::default()).unwrap();
  let call=first.try_call(2,vec![]).unwrap();let until=Instant::now()+Duration::from_secs(2);
  while lock(&first.state).wait.is_none(){assert!(Instant::now()<until);std::thread::sleep(Duration::from_millis(1));}
  let before=(first.snapshot(),second.snapshot());let next=catalog(2);
  assert!(service.upgrade_catalog_when_idle(&old,Arc::clone(&next)).is_err());
  assert_eq!((first.snapshot(),second.snapshot()),before);assert_eq!(lock(&second.state).core.code_image().version,1);
  call.cancel();assert!(matches!(call.receiver().recv_timeout(Duration::from_secs(1)).unwrap(),Err(Fault::Cancelled)));
  let applied=service.upgrade_catalog_when_idle(&old,next).unwrap();assert_eq!(applied.len(),3);
  assert_eq!(lock(&first.state).core.code_image().version,2);assert_eq!(lock(&second.state).core.code_image().version,2);
  drop(old);assert!(pin.upgrade().is_none());
  assert!(service.owner.terminate_child(first.id(),child,first.actor_type).unwrap());service.maintain();
  let restarted=service.owner.restart_child(first.id(),child,first.actor_type,Options::default()).unwrap();
  let restarted=service.owner.directory.get(restarted).unwrap();assert_eq!(lock(&restarted.state).core.code_image().version,2);
  let call=restarted.try_call(1,vec![Value::I64(1)]).unwrap();assert_eq!(call.receiver().recv_timeout(Duration::from_secs(1)).unwrap().unwrap(),cel_schema::Value::I64(101));
  service.shutdown();vm.shutdown();
 }
}
