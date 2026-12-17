//! Ref-correlated reply mailboxes. Kind/schema is metadata, never the Ref key.
use super::*;
use std::time::Instant;
use std::sync::atomic::AtomicU8;
use cel_mailbox::{Reference,RefMailbox};
use cel_distributed::rpc;
#[path="remote_ref.rs"]
mod remote;
#[path="remote_monitor.rs"]
mod watch;
#[path="remote_link.rs"] mod links;
pub(super) use links::Receipt as LinkReceipt;
pub(super) use watch::Receipt as WatchReceipt;
const MESSAGE_BYTES:usize=1024*1024;
const MAILBOX_BYTES:usize=1024*1024*1024;
const CALLER_MAILBOX_BYTES:usize=256*1024*1024;
const MAX_ERROR_TEXT_BYTES:usize=512;

fn clip_error_text(text:String)->String{
 if text.len()<=MAX_ERROR_TEXT_BYTES&&text.capacity()<=MAX_ERROR_TEXT_BYTES{return text;}
 let mut end=text.len().min(MAX_ERROR_TEXT_BYTES);
 while end>0&&!text.is_char_boundary(end){end-=1;}
 text[..end].to_owned()
}
fn err_payload(text:String)->Value{Value::Err(Box::new(Value::Text(clip_error_text(text))))}
fn provable_value_upper_bound(shape:&ValueShape)->Option<usize>{
 let slot=std::mem::size_of::<Value>();
 match shape{
  ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_)|ValueShape::Wide(_)
  |ValueShape::Float(_)|ValueShape::Bool|ValueShape::Char=>Some(slot),
  ValueShape::Option(inner)=>slot.checked_add(provable_value_upper_bound(inner)?),
  ValueShape::Result(ok,err)=>{
   let ok=provable_value_upper_bound(ok)?;let err=provable_value_upper_bound(err)?;
   slot.checked_add(ok.max(err))
  },
  ValueShape::Enum{variants,..}=>{
   let mut best=0usize;
   for(_,payload)in variants{if let Some(shape)=payload{best=best.max(provable_value_upper_bound(shape)?);}}
   slot.checked_add(best)
  },
  ValueShape::Struct{fields,..}=>{
   // Account for Vec capacity slack up to 2x length for Record storage.
   let mut total=slot.checked_add(fields.len().checked_mul(2)?.checked_mul(slot)?)?;
   for(_,field)in fields{total=total.checked_add(provable_value_upper_bound(field)?.saturating_sub(slot))?;}
   Some(total)
  },
  ValueShape::Array(element,len)=>{
   let elem=provable_value_upper_bound(element)?;
   let slots=len.checked_mul(2)?.checked_mul(slot)?;
   let extra=len.checked_mul(elem.saturating_sub(slot))?;
   slot.checked_add(slots)?.checked_add(extra)
  },
  ValueShape::Text|ValueShape::HeapText|ValueShape::Atom|ValueShape::Vector(_)
  |ValueShape::Map(_)|ValueShape::Binary|ValueShape::Slice(_)=>None,
 }
}
fn reply_reservation_bytes(shape:&ValueShape)->usize{
 let slot=std::mem::size_of::<Value>();
 let err_bound=slot.saturating_mul(2).saturating_add(MAX_ERROR_TEXT_BYTES);
 let ok_bound=provable_value_upper_bound(shape)
  .and_then(|value|slot.checked_mul(2)?.checked_add(value))
  .unwrap_or(MESSAGE_BYTES);
 ok_bound.max(err_bound).min(MESSAGE_BYTES)
}

struct Bytes { global:Arc<AtomicUsize>,caller:Arc<AtomicUsize>,count:usize }
impl Bytes{
 fn settle(&mut self,actual:usize)->Result<(),Fault>{
  if actual<=self.count{
   let refund=self.count-actual;
   if refund>0{
    self.global.fetch_sub(refund,Ordering::AcqRel);
    self.caller.fetch_sub(refund,Ordering::AcqRel);
    self.count=actual;
   }
   return Ok(());
  }
  let extra=actual-self.count;
  self.global.try_update(Ordering::AcqRel,Ordering::Acquire,|used|used.checked_add(extra).filter(|total|*total<=MAILBOX_BYTES))
   .map_err(|_|invalid("Ref reply mailbox byte budget reached"))?;
  if self.caller.try_update(Ordering::AcqRel,Ordering::Acquire,|used|used.checked_add(extra).filter(|total|*total<=CALLER_MAILBOX_BYTES)).is_err(){
   self.global.fetch_sub(extra,Ordering::AcqRel);
   return Err(invalid("Ref reply mailbox byte budget reached"));
  }
  self.count=actual;
  Ok(())
 }
}
impl Drop for Bytes{
 fn drop(&mut self){
  self.global.fetch_sub(self.count,Ordering::AcqRel);
  self.caller.fetch_sub(self.count,Ordering::AcqRel);
 }
}
pub(super) struct Message { actor:u128,handler:u32,value:Value,arrived:Instant,_bytes:Bytes }
struct Inbox { queue:Arc<RefMailbox<Message>>,pending:usize,bytes:Arc<AtomicUsize> }
pub(super) struct StartReceipt { state:Arc<AtomicU8>,committed:bool }
impl StartReceipt{pub(super) fn commit(mut self){self.state.store(1,Ordering::Release);self.committed=true;}}
impl Drop for StartReceipt{fn drop(&mut self){if !self.committed{self.state.store(2,Ordering::Release);}}}
#[expect(clippy::large_enum_variant)] // Keep local/remote request custody inline on the call path.
enum Work{Local(Option<LocalCall>),Remote{binding:rpc::Binding,plan:Arc<Plan>,payload:Option<Vec<u8>>,pending:Option<rpc::Pending>,options:crate::owned_async::Options}}
struct Request { caller:u64,reference:Reference,actor:u128,handler:u32,work:Work,_permit:Permit,bytes:Option<Bytes>,start:Arc<AtomicU8> }
impl Drop for Request{fn drop(&mut self){if let Work::Local(Some(call))=&self.work{call.cancel();}}}
struct Receive { caller:u64,reference:Reference,actor:u128,handler:u32,at:Option<Instant>,effect:Effect,permit:Permit,unwrap:bool }
struct Select{caller:u64,keys:Vec<Reference>,at:Option<Instant>,shutdown:bool,effect:Effect,permit:Permit}
pub(super) struct State { scoped:HashMap<(u64,Reference),Weak<AtomicBool>>,selects:Vec<Select>,capacity:usize,inboxes:HashMap<u64,Inbox>,requests:Vec<Request>,request_starts:HashMap<(u64,Reference),Arc<AtomicU8>>,receives:Vec<Receive>,bytes:Arc<AtomicUsize>,remote:Option<rpc::Handle>,node_control:Option<cel_distributed::rpc_node::NodeControl>,imports:BTreeMap<u64,rpc::Binding>,next_import:u64,lookups:Vec<remote::Lookup>,control_ops:Vec<remote::PendingControl>,watches:watch::State,links:links::State }
fn reference(value:&Value)->Result<Reference,Fault>{
 let Value::Record(parts)=value else{return Err(invalid("Ref carrier is missing"));};
 let [Value::U64(a),Value::U64(b),Value::U64(serial)]=parts.as_slice() else{return Err(invalid("invalid Ref carrier"));};
 Reference::from_parts([*a,*b,*serial]).map_err(|_|invalid("invalid Ref identity"))
}
fn value(reference:Reference)->Value{Value::Record(reference.parts().into_iter().map(Value::U64).collect())}
fn ok(payload:Value)->Value{Value::Ok(Box::new(Value::Some(Box::new(payload))))}
impl State{
 pub(super) fn new(capacity:usize,remote:Option<rpc::Handle>)->Self{Self{scoped:HashMap::new(),selects:Vec::new(),capacity,inboxes:HashMap::new(),requests:vec![],request_starts:HashMap::new(),receives:vec![],bytes:Arc::new(AtomicUsize::new(0)),remote,node_control:None,imports:BTreeMap::new(),next_import:1,lookups:vec![],control_ops:vec![],watches:watch::State::default(),links:links::State::default()}}
 pub(super) fn set_node_control(&mut self,control:cel_distributed::rpc_node::NodeControl){self.node_control=Some(control);}
 pub(super) fn has_waiters(&self)->bool{!self.receives.is_empty()||!self.selects.is_empty()}
 pub(super) fn attach_node(&mut self,node:rpc::Handle,root:Option<Arc<crate::scheduled_actor::ScheduledActor>>)->Result<(),Fault>{
  if self.remote.is_some()||!self.lookups.is_empty()||!self.control_ops.is_empty()||!self.requests.is_empty()||!self.imports.is_empty(){return Err(invalid("node context is already attached or active"));}
  if let Some(root)=root{self.links.bind_root(&node,root)?;}
  self.remote=Some(node);Ok(())
 }
 pub(super) fn bind_export(&mut self,address:cel_distributed::RemoteActor,root:Arc<crate::scheduled_actor::ScheduledActor>)->Result<(),Fault>{
  let node=self.remote.as_ref().ok_or_else(||invalid("node is not attached"))?;self.links.bind_export(node,address,root)
 }
 fn reserve(&mut self,caller:u64,count:usize)->Result<Bytes,Fault>{
  let caller_bytes=Arc::clone(&self.inbox(caller).bytes);
  self.bytes.try_update(Ordering::AcqRel,Ordering::Acquire,|used|used.checked_add(count).filter(|total|*total<=MAILBOX_BYTES))
   .map_err(|_|invalid("Ref reply mailbox byte budget reached"))?;
  if caller_bytes.try_update(Ordering::AcqRel,Ordering::Acquire,|used|used.checked_add(count).filter(|total|*total<=CALLER_MAILBOX_BYTES)).is_err(){
   self.bytes.fetch_sub(count,Ordering::AcqRel);
   return Err(invalid("Ref reply mailbox byte budget reached"));
  }
  Ok(Bytes{global:Arc::clone(&self.bytes),caller:caller_bytes,count})
 }
 fn inbox(&mut self,caller:u64)->&mut Inbox{let cap=if self.capacity==0{usize::MAX}else{self.capacity};self.inboxes.entry(caller).or_insert_with(||Inbox{queue:Arc::new(RefMailbox::new(cap)),pending:0,bytes:Arc::new(AtomicUsize::new(0))})}
 fn room(&mut self,caller:u64)->Result<(),Fault>{let capacity=self.capacity;let inbox=self.inbox(caller);
  if capacity>0&&inbox.queue.len()+inbox.pending>=capacity{Err(invalid("Ref reply mailbox is full"))}else{Ok(())}
 }
 #[allow(clippy::result_large_err)] // Caller retains the one-shot effect when admission fails.
 pub(super) fn route(&mut self,owner:&Owner,catalog:&Catalog,mut job:Job,operation:&Operation,ready:&mut VecDeque<Ready>)->Result<(),(Fault,Effect)>{
  let fail=|fault,job:Job|Err((fault,job.effect));
  if matches!(operation.kind,Kind::LinkRemote|Kind::UnlinkRemote|Kind::ReceiveRemoteExit){return self.link_route(owner,catalog,job,operation,ready);}
  if operation.kind==Kind::MakeRef{
   return match Reference::fresh(){Ok(reference)=>{result(job.effect,Some(value(reference)),job.permit,ready);Ok(())},Err(error)=>fail(invalid(format!("make_ref: {error:?}")),job)};
  }
  if operation.kind==Kind::RefEqual{
   let args=&job.effect.request().arguments;
   let same=reference(&args[0]).and_then(|a|reference(&args[1]).map(|b|a==b));
   return match same{Ok(same)=>{result(job.effect,Some(Value::Bool(same)),job.permit,ready);Ok(())},Err(fault)=>fail(fault,job)};
  }
  if matches!(operation.kind,Kind::MonitorNode|Kind::NodeDown|Kind::DemonitorNode|Kind::MonitorRemote|Kind::RemoteDown|Kind::DemonitorRemote){return self.watch_route(owner,catalog,job,operation,ready);}
  if celc_actor::local_actor::is_remote_operation(operation.kind){return self.remote_route(owner,catalog,job,operation,ready);}
  if matches!(operation.kind,Kind::WaitAny|Kind::WaitAnyShutdown){
   let [Value::Vector{elements,..},Value::U64(milliseconds)]=job.effect.request().arguments.as_slice()else{return fail(invalid("wait_any requires Vec<Ref>,timeout"),job);};
   let at=if *milliseconds==u64::MAX{None}else{let Some(at)=Instant::now().checked_add(Duration::from_millis(*milliseconds)) else{return fail(invalid("wait_any timeout overflow"),job);};Some(at)};
   let keys=match elements.iter().map(reference).collect::<Result<Vec<_>,_>>(){Ok(keys)=>keys,Err(fault)=>return fail(fault,job)};
   let mut unique=std::collections::HashSet::new();if keys.iter().any(|key|!unique.insert(*key)){return fail(invalid("wait_any rejects duplicate refs"),job);}
   self.selects.push(Select{caller:job.caller,keys,at,shutdown:operation.kind==Kind::WaitAnyShutdown,effect:job.effect,permit:job.permit});return Ok(());
  }
  if operation.kind==Kind::CancelRequest{
   let selected=match reference(&job.effect.request().arguments[0]){Ok(key)=>key,Err(fault)=>return fail(fault,job)};
   self.scoped.remove(&(job.caller,selected));let mut changed=false;
   if let Some(start)=self.request_starts.get(&(job.caller,selected)){changed|=start.swap(2,Ordering::AcqRel)!=2;}
   if let Some(inbox)=self.inboxes.get(&job.caller){while let Ok(Some(claim))=inbox.queue.try_claim(selected){drop(claim.commit());changed=true;}}
   result(job.effect,Some(Value::Bool(changed)),job.permit,ready);return Ok(());
  }
  let plan=&catalog.plans[&operation.actor];let actor=plan.contract().actor_type_id;let handler=operation.handler.unwrap();
  if matches!(operation.kind,Kind::Receive|Kind::ReceiveValue){
   let args=&job.effect.request().arguments;
   let selected=match reference(&args[0]){Ok(reference)=>reference,Err(fault)=>return fail(fault,job)};
   let Value::U64(milliseconds)=args[1] else{return fail(invalid("receive timeout requires u64 milliseconds"),job);};
   let at=if milliseconds==u64::MAX{None}else{let Some(at)=Instant::now().checked_add(Duration::from_millis(milliseconds)) else{return fail(invalid("receive timeout overflow"),job);};Some(at)};
   self.receives.push(Receive{caller:job.caller,reference:selected,actor,handler,at,effect:job.effect,permit:job.permit,unwrap:operation.kind==Kind::ReceiveValue});return Ok(());
  }
  let arguments=job.effect.take_arguments();
  let Some(Value::Record(receiver))=arguments.first() else{return fail(invalid("request/post needs ActorRef"),job);};
  let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return fail(invalid("invalid request/post ActorRef"),job);};
  if *domain!=owner.domain(){return fail(invalid("ActorRef belongs to a different runtime"),job);}
  let slot=*slot;
  macro_rules! reject_request{($fault:expr)=>{{let fault:Fault=$fault;
   if operation.kind==Kind::TryRequest{result(job.effect,Some(Value::Err(Box::new(Value::Text(format!("{fault:?}"))))),job.permit,ready);return Ok(());}
   return Err((fault,job.effect));
  }}}
  if let Err(fault)=owner.validate_actor(slot,actor){reject_request!(fault);}
  if operation.kind==Kind::Post{
   let selected=match reference(&arguments[1]){Ok(reference)=>reference,Err(fault)=>return fail(fault,job)};
   if let Err(fault)=self.room(slot){return fail(fault,job);}
   let payload=ok(arguments.into_iter().nth(2).unwrap());
   let count=match crate::eval::logical_value_bytes(&payload){Ok(count)=>count,Err(fault)=>return fail(fault,job)};
   let bytes=match self.reserve(slot,count){Ok(bytes)=>bytes,Err(fault)=>return fail(fault,job)};
   let message=Message{actor,handler,value:payload,arrived:Instant::now(),_bytes:bytes};
   let inbox=self.inbox(slot);
   if inbox.queue.try_send(selected,message).is_err(){return fail(invalid("post mailbox admission failed"),job);}
   result(job.effect,None,job.permit,ready);return Ok(());
  }
  if let Err(fault)=self.room(job.caller){reject_request!(fault);}
  let shape=plan.contract().handlers.iter().find(|candidate|candidate.id==handler).unwrap().output.clone().unwrap();
  // Reserve a provable upper bound BEFORE admitting the request, so its future
  // reply cannot be displaced by subsequent post/request traffic; settle to
  // actual logical bytes when the reply is enqueued.
  let bytes=match self.reserve(job.caller,reply_reservation_bytes(&shape)){Ok(bytes)=>bytes,Err(fault)=>{reject_request!(fault);}};
  let selected=match Reference::fresh(){Ok(reference)=>reference,Err(error)=>{reject_request!(invalid(format!("request Ref: {error:?}")));}};
  let mut options=job.effect.execution_options();options.cancel=None;
  let call=match owner.admit_local(slot,actor,handler,arguments.into_iter().skip(1).collect(),options){Ok(call)=>call,Err(fault)=>{reject_request!(fault);}};
  if call.service_control(){job.permit.control();}
  if job.effect.execution_options().shared.as_ref().is_some_and(|budget|budget.is_scoped_work())||owner.scoped_source(job.caller,&job.effect.task_scope(),slot,actor).is_ok(){self.scoped.insert((job.caller,selected),job.effect.task_scope());}
  self.inbox(job.caller).pending+=1;
  let start=Arc::new(AtomicU8::new(0));let receipt=StartReceipt{state:Arc::clone(&start),committed:false};
  let reference=if operation.kind==Kind::TryRequest{Value::Ok(Box::new(value(selected)))}else{value(selected)};
  match job.effect.encode_result(Some(reference)){
   Ok(reply)=>ready.push_back(Ready{reply:Some(reply),_permit:job.permit.clone(),receipt:None,reference:None,start:Some(receipt),watch:None,link_exit:None}),
   Err((fault,effect,_))=>{effect.fail(fault);drop(receipt);},
  }
  self.request_starts.insert((job.caller,selected),Arc::clone(&start));
  self.requests.push(Request{caller:job.caller,reference:selected,actor,handler,work:Work::Local(Some(call)),_permit:job.permit,bytes:Some(bytes),start});
  Ok(())
 }
 pub(super) fn sweep(&mut self,owner:&Owner,handle:&Handle,ready:&mut VecDeque<Ready>){
  let ended=self.scoped.iter().filter(|(_,scope)|scope.upgrade().is_none_or(|live|!live.load(Ordering::Acquire))).map(|(key,_)|*key).collect::<Vec<_>>();
  for(caller,key)in ended{
   self.scoped.remove(&(caller,key));if let Some(start)=self.request_starts.get(&(caller,key)){start.store(2,Ordering::Release);}
   if let Some(inbox)=self.inboxes.get(&caller){while let Ok(Some(claim))=inbox.queue.try_claim(key){drop(claim.commit());}}
  }
  self.sweep_lookups(owner,ready);
  self.sweep_watches(owner,ready);
  self.sweep_links(owner,ready);
  let mut keep=Vec::new();
  for mut request in self.requests.drain(..){
   let remote_failure=match &request.work{Work::Remote{options,..}=>options.shared.as_ref().and_then(|budget|budget.failure()).or_else(||options.deadline.filter(|at|Instant::now()>=*at).map(|_|Fault::DeadlineExceeded)),_=>None};
   if !owner.actor_live(request.caller)||request.start.load(Ordering::Acquire)==2{
    if let Work::Local(call)=&mut request.work{if let Some(call)=call.take(){call.cancel();handle.collect(call.report());}}
    self.request_starts.remove(&(request.caller,request.reference));
    if let Some(inbox)=self.inboxes.get_mut(&request.caller){inbox.pending-=1;}continue;
   }
   if request.start.load(Ordering::Acquire)==0{keep.push(request);continue;}
   let payload=match &mut request.work{
    Work::Local(call)=>{
     let active=call.as_ref().unwrap();
     let received=match active.receiver().try_recv(){Ok(value)=>value,Err(TryRecvError::Empty)=>{keep.push(request);continue;},Err(TryRecvError::Disconnected)=>Err(Fault::Cancelled)};
     handle.collect(active.report());active.finish_scope();*call=None;
     received.and_then(|value|value.ok_or_else(||invalid("local reply missing value")))
    },
    work@Work::Remote{..}=>match remote_failure.map(Err).or_else(||remote::poll(work,self.remote.as_ref(),request.reference,request.handler)){
     Some(value)=>value,None=>{keep.push(request);continue;},
    },
   };
   self.request_starts.remove(&(request.caller,request.reference));
   let mut bytes=request.bytes.take().unwrap();
   let payload=match payload{Ok(value)=>ok(value),Err(fault)=>err_payload(format!("{fault:?}"))};
   let payload=match crate::eval::logical_value_bytes(&payload){
    Ok(actual)=>match bytes.settle(actual){
     Ok(())=>payload,
     Err(fault)=>{
      let error=err_payload(format!("{fault:?}"));
      let err_actual=crate::eval::logical_value_bytes(&error).unwrap_or(bytes.count).min(bytes.count);
      let _=bytes.settle(err_actual);
      error
     }
    },
    Err(_)=>{
     let error=err_payload("reply size overflow".into());
     let err_actual=crate::eval::logical_value_bytes(&error).unwrap_or(bytes.count).min(bytes.count);
     let _=bytes.settle(err_actual);
     error
    },
   };
   if let Some(inbox)=self.inboxes.get_mut(&request.caller){
    inbox.pending-=1;
    let message=Message{actor:request.actor,handler:request.handler,value:payload,arrived:Instant::now(),_bytes:bytes};
    // Its slot was reserved at request admission; no other producer can fill it.
    if inbox.queue.try_send(request.reference,message).is_err(){handle.failure(invalid("reserved Ref reply mailbox slot was lost"));}
   }
  }self.requests=keep;
  self.inboxes.retain(|caller,_|owner.actor_live(*caller));
  let mut keep=Vec::new();
  for receive in self.receives.drain(..){
   if !receive.effect.is_pending(){continue;}
   let selected=self.inboxes.get(&receive.caller).and_then(|inbox|inbox.queue.try_claim(receive.reference).ok().flatten());
   if let Some(claim)=selected{
    // A zero/expired timeout may only select messages admitted by its cutoff.
    // Polling delay must not make a late reply win an already expired receive.
    if receive.at.is_some_and(|at|claim.value().arrived>at){
     drop(claim);result(receive.effect,Some(Value::Ok(Box::new(Value::None))),receive.permit,ready);continue;
    }
    if claim.value().actor!=receive.actor||claim.value().handler!=receive.handler{
     receive.effect.fail(invalid("receive reply schema differs; message retained at its original position"));continue;
    }
    let payload=if receive.unwrap{match &claim.value().value{
     Value::Ok(value)=>match value.as_ref(){Value::Some(value)=>value.as_ref(),_=>{receive.effect.fail(invalid("select branch returned no result"));drop(claim.commit());continue;}},
     Value::Err(error)=>{let error=invalid(format!("select branch failed: {error:?}"));drop(claim.commit());receive.effect.fail(error);continue;},
     _=>{receive.effect.fail(invalid("invalid select branch result"));continue;},
    }}else{&claim.value().value};
    match receive.effect.encode_borrowed_result(payload){
     Ok(reply)=>ready.push_back(Ready{reply:Some(reply),_permit:receive.permit,receipt:None,reference:Some(claim),start:None,watch:None,link_exit:None}),
     Err((fault,effect))=>effect.fail(fault),
    }
   }else if receive.at.is_some_and(|at|Instant::now()>=at){
    if receive.unwrap{receive.effect.fail(Fault::DeadlineExceeded);}else{result(receive.effect,Some(Value::Ok(Box::new(Value::None))),receive.permit,ready);}
   }else{keep.push(receive);}
  }self.receives=keep;
  let mut keep=Vec::new();
  for selected in self.selects.drain(..){
   if !selected.effect.is_pending(){continue;}
   let claim=self.inboxes.get(&selected.caller).and_then(|inbox|inbox.queue.try_claim_select(&selected.keys).ok().flatten());
   let index=claim.as_ref().filter(|claim|selected.at.is_none_or(|at|claim.value().arrived<=at)).and_then(|claim|selected.keys.iter().position(|key|*key==claim.key()));
   drop(claim); // Readiness does not consume or reorder the typed reply.
   if let Some(index)=index{result(selected.effect,Some(ok(Value::U64(index as u64))),selected.permit,ready);}
   else if selected.at.is_some_and(|at|Instant::now()>=at)||selected.shutdown&&owner.shutdown_requested(){result(selected.effect,Some(Value::Ok(Box::new(Value::None))),selected.permit,ready);}
   else{keep.push(selected);}
  }self.selects=keep;

 }
}
impl Drop for State{fn drop(&mut self){for select in self.selects.drain(..){select.effect.cancel_wait();}for receive in self.receives.drain(..){receive.effect.cancel_wait();}for lookup in self.lookups.drain(..){lookup.effect.cancel_wait();}if let Some(node)=&self.remote{self.links.retire_exports(node);}}}

#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn small_reply_shapes_use_provable_small_reservation_and_settle_to_actual(){
  let u64_reserved=reply_reservation_bytes(&ValueShape::U64);
  assert!(u64_reserved<2048,"expected small reservation, got {u64_reserved}");
  let ok_bytes=crate::eval::logical_value_bytes(&ok(Value::U64(42))).unwrap();
  let err_bytes=crate::eval::logical_value_bytes(&err_payload("x".repeat(4096))).unwrap();
  assert!(ok_bytes<=u64_reserved,"ok={ok_bytes} > reserved={u64_reserved}");
  assert!(err_bytes<=u64_reserved,"err={err_bytes} > reserved={u64_reserved}");
  assert_eq!(reply_reservation_bytes(&ValueShape::HeapText),MESSAGE_BYTES);
  assert_eq!(reply_reservation_bytes(&ValueShape::Binary),MESSAGE_BYTES);
  let mut state=State::new(16,None);
  let mut guard=state.reserve(7,u64_reserved).unwrap();
  assert_eq!(state.bytes.load(Ordering::Acquire),u64_reserved);
  assert_eq!(state.inboxes[&7].bytes.load(Ordering::Acquire),u64_reserved);
  guard.settle(ok_bytes).unwrap();
  assert_eq!(state.bytes.load(Ordering::Acquire),ok_bytes);
  assert_eq!(state.inboxes[&7].bytes.load(Ordering::Acquire),ok_bytes);
  drop(guard);
  assert_eq!(state.bytes.load(Ordering::Acquire),0);
  assert_eq!(state.inboxes[&7].bytes.load(Ordering::Acquire),0);
 }
 #[test]
 fn caller_budget_rollback_leaves_global_budget_clean(){
  let mut state=State::new(16,None);
  let mut guards=Vec::new();
  for _ in 0..8{guards.push(state.reserve(1,CALLER_MAILBOX_BYTES/8).unwrap());}
  assert!(state.reserve(1,1).is_err());
  assert_eq!(state.bytes.load(Ordering::Acquire),CALLER_MAILBOX_BYTES);
  // Another caller can still reserve from global budget.
  let other=state.reserve(2,1024).unwrap();
  assert_eq!(state.bytes.load(Ordering::Acquire),CALLER_MAILBOX_BYTES+1024);
  drop(other);drop(guards);
  assert_eq!(state.bytes.load(Ordering::Acquire),0);
 }
 #[test]
 fn large_reply_beyond_initial_reservation_settles_accurately(){
  let mut state=State::new(16,None);
  let mut guard=state.reserve(9,MESSAGE_BYTES).unwrap();
  let two_mib=2*1024*1024;
  guard.settle(two_mib).unwrap();
  assert_eq!(state.bytes.load(Ordering::Acquire),two_mib);
  assert_eq!(state.inboxes[&9].bytes.load(Ordering::Acquire),two_mib);
  drop(guard);
  assert_eq!(state.bytes.load(Ordering::Acquire),0);
  assert_eq!(state.inboxes[&9].bytes.load(Ordering::Acquire),0);
 }

 #[test]
 fn ref_actor_sweep_cleans_dead_refs_and_preserves_live(){
  let source="actor Echo{state{n:u64=0;}on Ping()->u64{return state.n;}}";
  let ast=celc_actor::local_actor::prepare(&celc_parser::parse(source).unwrap()).unwrap();
  let catalog=Arc::new(crate::local_actor::Catalog::compile(&ast,Arc::new(CodeImage::new(1,[0;32],1,()))).unwrap());
  let vm=cel_runtime::Vm::new(1,16).unwrap();
  let service=crate::scheduled_actor::Service::attach_local(&vm,crate::scheduled_actor::Config::default(),catalog.clone(),8,None).unwrap();
  let plan=catalog.plans()["Echo"].clone();

  let live_actor=service.spawn(plan.clone(),catalog.image(),8).unwrap();
  let dead_actor=service.spawn(plan,catalog.image(),8).unwrap();
  let live_id=live_actor.id();
  let dead_id=dead_actor.id();

  // Stop dead_actor and reap it so owner.actor_live(dead_id) == false.
  dead_actor.stop_with_reason(crate::scheduled_actor::ExitReason::Normal);
  service.test_owner().reap_stopped();
  assert!(service.test_owner().actor_live(live_id));
  assert!(!service.test_owner().actor_live(dead_id));

  let mut state=State::new(16,None);
  let live_bytes=state.reserve(live_id,256).unwrap();
  let dead_bytes=state.reserve(dead_id,512).unwrap();
  let r_live=Reference::fresh().unwrap();
  let r_dead=Reference::fresh().unwrap();
  state.inboxes.get_mut(&live_id).unwrap().queue.try_send(r_live,Message{actor:1,handler:0,value:ok(Value::U64(7)),arrived:Instant::now(),_bytes:live_bytes}).ok().unwrap();
  state.inboxes.get_mut(&dead_id).unwrap().queue.try_send(r_dead,Message{actor:1,handler:0,value:ok(Value::U64(9)),arrived:Instant::now(),_bytes:dead_bytes}).ok().unwrap();
  assert_eq!(state.bytes.load(Ordering::Acquire),768);

  let handle=service.test_local_handle();
  let mut ready=VecDeque::new();
  state.sweep(service.test_owner(),&handle,&mut ready);

  assert!(state.inboxes.contains_key(&live_id),"live actor inbox must be preserved");
  assert!(!state.inboxes.contains_key(&dead_id),"dead actor inbox must be swept");
  assert_eq!(state.bytes.load(Ordering::Acquire),256,"dead actor inbox bytes must be reclaimed");
  assert_eq!(state.inboxes[&live_id].queue.len(),1);
 }

}
