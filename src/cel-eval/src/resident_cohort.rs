//! Owned publication cohorts coordinate metadata with the VM drain barriers.
use super::*;
use std::collections::BTreeSet;
use cel_distributed::rpc::{self,ExportUpdate};
use cel_nested_vm::scheduled_actor::{CatalogUpdate,CatalogUpgrade,ReleasePhase};
pub enum PublicationGroup{Session(Session),Pool(Pool)}
impl PublicationGroup{
 pub fn contract(&self)->&celc_actor::nested_contract::ActorTypeContract{self.session().contract()}
 pub fn prepare_signed_publication(&self,bytes:&[u8],trusted:&std::collections::HashMap<String,ed25519_dalek::VerifyingKey>,entry:&str,minimum:u64)->Result<PreparedPublication>{self.session().prepare_signed_publication(bytes,trusted,entry,minimum)}
 /// Nonblocking typed dispatch for hosts multiplexing business and control.
 pub fn admit_request(&self,incoming:&rpc::Incoming,node:&rpc::Handle)->Result<RemoteContinuation>{
  if !matches!(incoming.operation,rpc::IncomingKind::Call)||!incoming.export_current()||!incoming.session_open()||Instant::now()>=incoming.deadline{return Err(error("publish","E_ADMISSION","request is stale or expired"));}
  let roots=self.roots().into_iter().collect();
  let(_,owner,handlers)=node.owned_exports(&roots).into_iter().find(|(binding,_,_)|binding.address==incoming.binding.address).ok_or_else(||error("publish","E_ROUTE","export is not owned by this group"))?;
  if !handlers.contains(&incoming.handler){return Err(error("publish","E_HANDLER","Handler is not exported"));}
  let session=self.session();let plan=Arc::clone(&session.plan.root);let contract=plan.contract();
  if incoming.binding.version!=contract.version||incoming.binding.directory!=contract.directory_hash{return Err(error("publish","E_SCHEMA","request contract changed"));}
  let(handler,request,args)=contract.decode_message(&incoming.payload).map_err(|detail|error("publish","E_SCHEMA",detail.0))?;
  if handler!=incoming.handler||request!=u128::from(incoming.reference.parts()[2]){return Err(error("publish","E_SCHEMA","request correlation differs"));}
  let config=&session.plan.config;let root=self.root(owner).ok_or_else(||error("publish","E_ROUTE","Actor is gone"))?;
  let options=owned_async::Options{deadline:Some(incoming.deadline.min(Instant::now()+config.request_timeout)),max_depth:config.options.max_depth,max_memory_bytes:config.options.max_memory_bytes,max_output_bytes:config.options.max_output_bytes,shared:Some(Arc::new(owned_async::SharedBudget::new(config.options.max_output_bytes))),..Default::default()};
  let call=if incoming.is_continuation(){root.try_call_continuation_with_options(handler,args,options)}else{root.try_call_with_options(handler,args,options)}.map_err(|rejected|error("publish","E_ADMISSION",format!("{:?}",rejected.fault)))?;
  Ok(RemoteContinuation{call,plan,handler,request})
 }
 fn root(&self,owner:u64)->Option<Arc<ScheduledActor>>{match self{Self::Session(session)=>(session.root.export_owner_id()==owner).then(||Arc::clone(&session.root)),Self::Pool(pool)=>pool.roots.values().find(|root|root.export_owner_id()==owner).cloned().or_else(||pool.first.as_ref().filter(|root|root.export_owner_id()==owner).cloned())}}
 fn session(&self)->&Session{match self{Self::Session(session)=>session,Self::Pool(pool)=>&pool.session}}
 fn session_mut(&mut self)->&mut Session{match self{Self::Session(session)=>session,Self::Pool(pool)=>&mut pool.session}}
 fn roots(&self)->Vec<u64>{match self{Self::Session(session)=>vec![session.root.export_owner_id()],Self::Pool(pool)=>pool.roots.values().map(|root|root.export_owner_id()).chain(pool.first.iter().map(|root|root.export_owner_id())).collect()}}
 fn local_root_ids(&self)->Vec<u64>{match self{Self::Session(session)=>vec![session.root.id()],Self::Pool(pool)=>pool.roots.keys().copied().chain(pool.first.iter().map(|root|root.id())).collect()}}
}
pub struct CohortMember{pub name:String,pub group:PublicationGroup,pub candidate:PreparedPublication}
pub struct PublicationCohort{members:Vec<(String,PublicationGroup,Option<PreparedPublication>)>,runtime:CatalogUpgrade,node:Option<rpc::Handle>,owners:BTreeSet<u64>,updates:Vec<ExportUpdate>,reports:Vec<Publication>}
/// Keeps the exact old reply contract alive if the VM finishes before the
/// host writes its response. Business execution is never retried on pressure.
pub struct RemoteContinuation{call:cel_nested_vm::scheduled_actor::Call,plan:Arc<ActorPlan>,handler:u32,request:u128}
impl RemoteContinuation{
 pub fn cancel(&self){self.call.cancel();}
 pub fn poll(&self)->Result<Option<Vec<u8>>>{
  let reply=match self.call.receiver().try_recv(){Ok(reply)=>reply,Err(std::sync::mpsc::TryRecvError::Empty)=>return Ok(None),Err(_)=>Err(cel_nested_vm::Fault::Cancelled)};
  let typed=match reply{
   Ok(wire)=>{let signature=self.plan.contract().handlers.iter().find(|handler|handler.id==self.handler).unwrap();let value=signature.output.as_ref().map(|shape|celc_actor::nested_contract::decode_typed(shape,&wire).map_err(|error|error.0)).transpose().map_err(|detail|error("publish","E_CAUSAL_REPLY",detail))?;celc_actor::nested_contract::TypedReply::Success(value)},
   Err(_)=>celc_actor::nested_contract::TypedReply::Failure(cel_wire::ResponseStatus::Cancelled),
  };
  self.plan.contract().encode_reply(self.handler,self.request,&typed).map(Some).map_err(|detail|error("publish","E_CAUSAL_REPLY",detail.0))
 }
}
impl PublicationCohort{
 /// Only the transport's causal kind can use this path. New external calls
 /// stay backpressured while the cohort waits for already admitted work.
 pub fn admit_continuation(&self,incoming:&rpc::Incoming)->Result<RemoteContinuation>{
  if !incoming.is_continuation()||!incoming.export_current()||!incoming.session_open()||Instant::now()>=incoming.deadline{return Err(error("publish","E_CAUSAL_ADMISSION","causal message is stale or expired"));}
  let update=self.updates.iter().find(|update|update.expected.address==incoming.binding.address&&update.handlers.contains(&incoming.handler)).ok_or_else(||error("publish","E_CAUSAL_ROUTE","causal export is not a cohort member"))?;
  let group=&self.members.iter().find(|(_,group,_)|group.roots().contains(&update.owner)).ok_or_else(||error("publish","E_CAUSAL_ROUTE","causal owner missing"))?.1;
  let session=group.session();let plan=Arc::clone(&session.plan.root);let contract=plan.contract();
  if incoming.binding.version!=contract.version||incoming.binding.directory!=contract.directory_hash{return Err(error("publish","E_CAUSAL_SCHEMA","causal contract version changed"));}
  let(handler,request,args)=contract.decode_message(&incoming.payload).map_err(|detail|error("publish","E_CAUSAL_SCHEMA",detail.0))?;
  if handler!=incoming.handler||request!=u128::from(incoming.reference.parts()[2]){return Err(error("publish","E_CAUSAL_SCHEMA","causal request correlation mismatch"));}
  let options=&session.plan.config.options;
  let call=group.root(update.owner).ok_or_else(||error("publish","E_CAUSAL_ROUTE","causal Actor is gone"))?.try_call_continuation_with_options(handler,args,owned_async::Options{
   deadline:Some(incoming.deadline),max_depth:options.max_depth,max_memory_bytes:options.max_memory_bytes,max_output_bytes:options.max_output_bytes,shared:Some(Arc::new(owned_async::SharedBudget::new(options.max_output_bytes))),..Default::default()
  }).map_err(|rejected|error("publish","E_CAUSAL_ADMISSION",format!("{:?}",rejected.fault)))?;
  Ok(RemoteContinuation{call,plan,handler,request})
 }
 /// Candidates must already have passed signature and compatibility checks.
 /// Ownership prevents the embedding from dispatching through stale metadata.
 pub fn queue(members:Vec<CohortMember>,node:Option<rpc::Handle>,timeout:Duration)->std::result::Result<Self,(Vec<Diagnostic>,Vec<CohortMember>)>{
  let validate=||->Result<(Vec<CatalogUpdate>,BTreeSet<u64>,Vec<ExportUpdate>)>{
   let mut names=BTreeSet::new();let mut roots=std::collections::BTreeMap::new();let mut targets=vec![];
   if members.is_empty(){return Err(error("publish","E_COHORT_LIMIT","cohort requires at least 1 VM group"));}
   for member in &members{
    let session=member.group.session();
    if member.name.is_empty()||!names.insert(member.name.clone())||!member.candidate.matches_plan(&session.plan)||session.stopped{return Err(error("publish","E_COHORT_MEMBER","duplicate, stale or stopped cohort member"));}
    if session.plan.config.attached_node!=node.is_some()||session.plan.config.runtime.node.is_some(){return Err(error("publish","E_COHORT_NODE","choose detached groups or groups attached to the same external endpoint"));}
    if node.is_some()&&!session.node_attached{return Err(error("publish","E_COHORT_NODE","cohort node context is not attached"));}
    for root in member.group.roots(){roots.insert(root,&member.candidate);}
    targets.push(CatalogUpdate{service:session.service.clone(),expected:Arc::clone(&session.plan.catalog),next:Arc::clone(&member.candidate.next.catalog)});
   }
   let owners=roots.keys().copied().collect::<BTreeSet<_>>();let mut updates=vec![];
   if let Some(node)=&node{
    for(binding,owner,handlers)in node.owned_exports(&owners){
     let candidate=roots[&owner];let old=members.iter().find(|member|member.group.roots().contains(&owner)).unwrap().group.session().contract();
     if binding.actor_type!=old.actor_type_id||binding.version!=old.version||binding.directory!=old.directory_hash||handlers!=candidate.handlers{return Err(error("publish","E_COHORT_EXPORT","cohort export does not match its signed member"));}
     updates.push(ExportUpdate{expected:binding,owner,version:candidate.next.contract().version,directory:candidate.next.contract().directory_hash,handlers});
    }
   }Ok((targets,owners,updates))
  };
  let(targets,owners,updates)=match validate(){Ok(value)=>value,Err(errors)=>return Err((errors,members))};
  let runtime=match CatalogUpgrade::queue(targets,timeout){Ok(value)=>value,Err(fault)=>return Err((error("publish","E_COHORT_QUEUE",format!("{fault:?}")),members))};
  Ok(Self{members:members.into_iter().map(|member|(member.name,member.group,Some(member.candidate))).collect(),runtime,node,owners,updates,reports:vec![]})
 }
 pub fn phase(&self)->ReleasePhase{self.runtime.phase()}
 pub fn poll_prepare(&mut self)->ReleasePhase{self.runtime.poll_prepare()}
 pub fn poll_drained(&mut self)->Result<bool>{self.runtime.poll_drained().map_err(|fault|error("publish","E_COHORT_DRAIN",format!("{fault:?}")))}
 pub fn reports(&self)->&[Publication]{&self.reports}
 pub fn commit(&mut self)->Result<()>{
  if matches!(self.phase(),ReleasePhase::Committed|ReleasePhase::Released){return Ok(());}
  let applied=if let Some(node)=&self.node{
   if self.owners.is_empty(){self.runtime.commit().map(|_|vec![]).map_err(|fault|error("publish","E_COHORT_COMMIT",format!("{fault:?}")))}
   else{match node.update_exports_for_owners_with(&self.owners,self.updates.clone(),||self.runtime.commit()){
    Ok((bindings,()))=>Ok(bindings),Err(rpc::ExportUpdateError::Apply(fault))=>Err(error("publish","E_COHORT_COMMIT",format!("{fault:?}"))),Err(rpc::ExportUpdateError::Directory(fault))=>Err(error("publish","E_COHORT_EXPORT",format!("{fault:?}"))),
   }}
  }else{self.runtime.commit().map(|_|vec![]).map_err(|fault|error("publish","E_COHORT_COMMIT",format!("{fault:?}")))}?;
  for(_,group,candidate)in &mut self.members{
   let candidate=candidate.take().unwrap();let mut report=candidate.empty_report();let roots=group.roots();let local_ids=group.local_root_ids();
   let service_revs=self.runtime.revisions_for(&group.session().service);
   report.actors=service_revs.len();
   report.revision=service_revs.iter().find(|(id,_)|local_ids.contains(id)).map_or(0,|(_,revision)|*revision);
   report.bindings=applied.iter().filter(|binding|self.updates.iter().any(|update|update.expected.address==binding.address&&roots.contains(&update.owner))).cloned().collect();
   if report.bindings.len()==1{report.binding=report.bindings.first().cloned();}
   group.session_mut().plan=candidate.next;self.reports.push(report);
  }Ok(())
 }
 pub fn release(&mut self)->Result<()>{self.runtime.release().map_err(|fault|error("publish","E_COHORT_RELEASE",format!("{fault:?}")))}
 pub fn abort(&mut self)->Result<()>{self.runtime.abort().map_err(|fault|error("publish","E_COHORT_ABORT",format!("{fault:?}")))}
 pub fn poll(&mut self)->Result<ReleasePhase>{if self.poll_prepare()==ReleasePhase::Prepared{self.commit()?;self.release()?;}Ok(self.phase())}
 #[expect(clippy::result_large_err)] // A pending cohort must retain all groups and release fences on rejection.
 pub fn into_groups(self)->std::result::Result<Vec<(String,PublicationGroup)>,Self>{
  if !matches!(self.phase(),ReleasePhase::Released|ReleasePhase::Aborted|ReleasePhase::Failed(_)){return Err(self);}
  Ok(self.members.into_iter().map(|(name,group,_)|(name,group)).collect())
 }
}
