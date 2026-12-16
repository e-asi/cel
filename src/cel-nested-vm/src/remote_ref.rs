//! Typed remote imports and requests share the exact-Ref reply mailbox.
use super::*;
use cel_distributed::node::NodeName;
use celc_actor::nested_contract::TypedReply;
enum LookupResult{Import,Boolean,Members}
pub(super) struct Lookup{caller:u64,pub(super) effect:Effect,permit:Permit,pending:rpc::Pending,kind:LookupResult}
pub(super) struct PendingControl{caller:u64,effect:Effect,permit:Permit,rx:std::sync::mpsc::Receiver<Result<bool,String>>}
fn timeout(options:&crate::owned_async::Options)->Result<Duration,Fault>{
 let remaining=options.deadline.map_or(Duration::from_secs(30),|at|at.saturating_duration_since(Instant::now())).min(Duration::from_secs(60));
 if remaining<Duration::from_millis(1){Err(Fault::DeadlineExceeded)}else{Ok(remaining)}
}
pub(super) fn poll(work:&mut Work,remote:Option<&rpc::Handle>,reference:Reference,handler:u32)->Option<Result<Value,Fault>>{
 let Work::Remote{binding,plan,payload,pending,options}=work else{unreachable!()};
 if pending.is_none(){
  let handle=match remote{Some(handle)=>handle,None=>return Some(Err(invalid("remote node is disabled")))};
  let duration=match timeout(options){Ok(value)=>value,Err(fault)=>return Some(Err(fault))};
  let limit=plan.contract().fixed_reply_limit(handler).unwrap_or(rpc::MAX_BODY);
  match handle.request_continuation_with_reply_limit(binding,reference,handler,payload.take().unwrap(),duration,limit){Ok(value)=>*pending=Some(value),Err(error)=>return Some(Err(invalid(error.to_string())))}
 }
 let reply=match pending.as_mut().unwrap().poll(){
  Ok(None)=>return None,Ok(Some(completion))=>completion.into_result(),Err(error)=>Err(error),
 };
 Some(match reply{
  Ok(rpc::Answer::Reply(bytes))=>plan.contract().decode_reply(&bytes,handler,u128::from(reference.parts()[2])).map_err(|_|invalid("remote reply schema mismatch")).and_then(|reply|match reply{
   TypedReply::Success(Some(value))=>Ok(value),TypedReply::Failure(status)=>Err(invalid(format!("remote request failed: {status:?}"))),_=>Err(invalid("remote reply has no value")),
  }),
  Ok(rpc::Answer::Rejected(reason))=>Err(invalid(reason)),Ok(_)=>Err(invalid("unexpected remote response")),Err(error)=>Err(invalid(error.to_string())),
 })
}
impl State{
 #[allow(clippy::result_large_err)]
 pub(super) fn remote_route(&mut self,owner:&Owner,catalog:&Catalog,mut job:Job,operation:&Operation,ready:&mut VecDeque<Ready>)->Result<(),(Fault,Effect)>{
  let fail=|fault,job:Job|Err((fault,job.effect));
  // A standalone runtime has the same queryable node identity as an OTP
  // node running without distribution. It has no connected peers.
  let Some(remote)=self.remote.clone() else{
   let value=match operation.kind {
    Kind::NodeName => Value::Text("nonode@nohost".into()),
    Kind::Nodes => Value::Vector{capacity:0,elements:Vec::new().into()},
    Kind::ConnectNode|Kind::DisconnectNode => Value::Err(Box::new(Value::Text("remote node is disabled".into()))),
    _ => return fail(invalid("remote node is disabled"),job),
   };
   result(job.effect,Some(value),job.permit,ready);return Ok(());
  };
  if matches!(operation.kind,Kind::ConnectNode|Kind::DisconnectNode){
   let [Value::Text(name)]=job.effect.request().arguments.as_slice() else{return fail(invalid("connect_node/disconnect_node requires a node name String"),job)};
   let peer=match NodeName::parse(name){
    Ok(peer)=>peer,
    Err(err)=>{
     result(job.effect,Some(Value::Err(Box::new(Value::Text(err.to_string())))),job.permit,ready);
     return Ok(());
    }
   };
   if operation.kind==Kind::ConnectNode{
    if let Some(control)=&self.node_control{
     let wait=timeout(&owner.remote_options(job.effect.execution_options())).unwrap_or(Duration::from_secs(5));
     match control.start_connect_peer(&peer,wait){
      Ok(rx)=>{self.control_ops.push(PendingControl{caller:job.caller,effect:job.effect,permit:job.permit,rx});return Ok(());}
      Err(msg)=>{result(job.effect,Some(Value::Err(Box::new(Value::Text(msg)))),job.permit,ready);return Ok(());}
     }
    }
    result(job.effect,Some(Value::Err(Box::new(Value::Text("node control plane is unavailable".into())))),job.permit,ready);
    return Ok(());
   }
   if let Some(control)=&self.node_control{
    match control.start_disconnect_peer(&peer){
     Ok(rx)=>{self.control_ops.push(PendingControl{caller:job.caller,effect:job.effect,permit:job.permit,rx});return Ok(());}
     Err(msg)=>{result(job.effect,Some(Value::Err(Box::new(Value::Text(msg)))),job.permit,ready);return Ok(());}
    }
   }
   let ok=remote.disconnect_peer(&peer);
   result(job.effect,Some(Value::Ok(Box::new(Value::Bool(ok)))),job.permit,ready);return Ok(());
  }
  if operation.kind==Kind::NodeInfo{
   let [Value::Text(name)]=job.effect.request().arguments.as_slice() else{return fail(invalid("node_info requires a node name String"),job)};
   let peer=match NodeName::parse(name){Ok(peer)=>peer,Err(_)=>return fail(invalid("invalid node_info name"),job)};
   let value=remote.peer_info(&peer).map(|info|Value::Some(Box::new(Value::Record(vec![
    Value::Text(info.peer.name.to_string()),Value::Bool(info.connected),Value::U64(info.connection_id),Value::U64(info.peer.incarnation),
    Value::Text(info.reason.map(rpc::reason_name).unwrap_or("").into()),Value::U64(info.received_ago_ms),Value::U64(info.sent_heartbeats),Value::U64(info.received_heartbeats),
    Value::U64(info.reconnect_attempts),Value::U64(info.reconnects),Value::U64(info.retry_in_ms),Value::Text(info.retry_error.unwrap_or("").into()),
    Value::U64(info.send_credit_frames),Value::U64(info.send_credit_bytes),Value::U64(info.receive_inflight_frames),Value::U64(info.receive_inflight_bytes),
    Value::U64(info.reply_credit_frames),Value::U64(info.reply_credit_bytes),Value::U64(info.reply_inflight_frames),Value::U64(info.reply_inflight_bytes),
   ])))).unwrap_or(Value::None);
   result(job.effect,Some(value),job.permit,ready);return Ok(());
  }
  if matches!(operation.kind,Kind::NodeName|Kind::Nodes){
   let value=if operation.kind==Kind::NodeName{Value::Text(remote.local().name.to_string())}else{
    let elements=remote.nodes().into_iter().map(|name|Value::Text(name.to_string())).collect::<Vec<_>>();
    Value::Vector{capacity:elements.len(),elements:elements.into()}
   };
   result(job.effect,Some(value),job.permit,ready);return Ok(());
  }
  let plan=&catalog.plans[&operation.actor];let contract=plan.contract();
  if matches!(operation.kind,Kind::RemoteSpawn|Kind::RemoteSpawnStart|Kind::RemoteGroupMembers){
   let arguments=job.effect.take_arguments();
   let pending=(||{
    let Some(Value::Text(node))=arguments.first()else{return Err(invalid("remote node name requires String"))};
    let peer=NodeName::parse(node).map_err(|_|invalid("invalid remote node name"))?;let timeout=timeout(&owner.remote_options(job.effect.execution_options()))?;
    if operation.kind==Kind::RemoteGroupMembers{
     let [_,Value::Text(group)]=arguments.as_slice()else{return Err(invalid("remote_group_members requires node/group Strings"))};
     return remote.remote_group_members(&peer,group,contract.actor_type_id,contract.version,contract.directory_hash,timeout).map_err(|e|invalid(e.to_string()));
    }
    let [_,Value::Text(entry),Value::Text(release),..]=arguments.as_slice()else{return Err(invalid("remote_spawn requires node/entry/release Strings"))};
    let release=rpc::parse_release_id(release).map_err(|_|invalid("spawn requires a pinned 64-digit release ID"))?;
    let initializer=if let Some(handler)=operation.handler{
     let signature=contract.handlers.iter().find(|h|h.id==handler).unwrap();
     if signature.arguments.iter().any(|field|celc_actor::local_actor::is_reference(&field.shape)){return Err(invalid("initializer cannot transfer runtime capabilities"));}
     let bytes=contract.encode_message(handler,0,&arguments[3..]).map_err(|_|invalid("initializer arguments failed encoding"))?;
     if bytes.len()>rpc::MAX_BODY-32{return Err(invalid("initializer arguments exceed spawn limit"));}Some((handler,bytes))
    }else{None};
    remote.spawn_remote(&peer,rpc::SpawnCall{entry:entry.clone(),release,actor:contract.actor_type_id,version:contract.version,directory:contract.directory_hash,initializer},timeout).map_err(|e|invalid(e.to_string()))
   })();
   let kind=if operation.kind==Kind::RemoteGroupMembers{LookupResult::Members}else{LookupResult::Import};
   match pending{
    Ok(pending)=>self.lookups.push(Lookup{caller:job.caller,effect:job.effect,permit:job.permit,pending,kind}),
    Err(fault)=>result(job.effect,Some(Value::Err(Box::new(Value::Text(format!("{fault:?}"))))),job.permit,ready),
   }return Ok(());
  }
  if operation.kind==Kind::Remote{
   let [Value::Text(node),Value::Text(key)]=job.effect.request().arguments.as_slice() else{return fail(invalid("invalid remote lookup"),job)};
   let pending=NodeName::parse(node).map_err(|_|invalid("invalid remote node name"))
    .and_then(|peer|timeout(&owner.remote_options(job.effect.execution_options())).and_then(|timeout|remote.lookup(&peer,key,contract.actor_type_id,contract.version,contract.directory_hash,timeout).map_err(|e|invalid(e.to_string()))));
   match pending{
    Ok(pending)=>self.lookups.push(Lookup{caller:job.caller,effect:job.effect,permit:job.permit,pending,kind:LookupResult::Import}),
    Err(fault)=>result(job.effect,Some(Value::Err(Box::new(Value::Text(format!("{fault:?}"))))),job.permit,ready),
   }return Ok(());
  }
  if matches!(operation.kind,Kind::RemoteStop|Kind::RemoteGroupJoin|Kind::RemoteGroupLeave){
   let args=job.effect.request().arguments.as_slice();
   let pending=(||{
    let Some(Value::Record(parts))=args.first()else{return Err(invalid("remote control requires RemoteRef"))};
    let [Value::U64(domain),Value::U64(id)]=parts.as_slice()else{return Err(invalid("invalid RemoteRef carrier"))};
    if *domain!=owner.domain(){return Err(invalid("RemoteRef belongs to another runtime"));}
    let binding=self.imports.get(id).ok_or_else(||invalid("stale RemoteRef"))?;
    if binding.actor_type!=contract.actor_type_id||binding.version!=contract.version||binding.directory!=contract.directory_hash{return Err(invalid("remote control contract mismatch"));}
    let timeout=timeout(&owner.remote_options(job.effect.execution_options()))?;
    if operation.kind==Kind::RemoteStop{return remote.stop_remote(binding,timeout).map_err(|e|invalid(e.to_string()));}
    let Some(Value::Text(group))=args.get(1)else{return Err(invalid("group name requires String"))};
    remote.remote_group_change(binding,group,operation.kind==Kind::RemoteGroupJoin,timeout).map_err(|e|invalid(e.to_string()))
   })();
   match pending{
    Ok(pending)=>self.lookups.push(Lookup{caller:job.caller,effect:job.effect,permit:job.permit,pending,kind:LookupResult::Boolean}),
    Err(fault)=>result(job.effect,Some(Value::Err(Box::new(Value::Text(format!("{fault:?}"))))),job.permit,ready),
   }return Ok(());
  }
  let handler=operation.handler.unwrap();let signature=contract.handlers.iter().find(|candidate|candidate.id==handler).unwrap();
  if signature.arguments.iter().any(|field|celc_actor::local_actor::is_reference(&field.shape))||signature.output.as_ref().is_some_and(celc_actor::local_actor::is_reference){return fail(invalid("remote calls cannot transfer runtime capabilities"),job);}
  let arguments=job.effect.take_arguments();
  let Some(Value::Record(carrier))=arguments.first() else{return fail(invalid("missing RemoteRef"),job)};
  let [Value::U64(domain),Value::U64(id)]=carrier.as_slice() else{return fail(invalid("invalid RemoteRef"),job)};
  if *domain!=owner.domain(){return fail(invalid("RemoteRef belongs to a different runtime"),job);}
  let Some(binding)=self.imports.get(id).cloned() else{return fail(invalid("stale RemoteRef"),job)};
  if binding.actor_type!=contract.actor_type_id||binding.version!=contract.version||binding.directory!=contract.directory_hash{return fail(invalid("RemoteRef contract mismatch"),job);}
  if let Err(fault)=self.room(job.caller){return fail(fault,job);}
  let bytes=match self.reserve(job.caller,reply_reservation_bytes(signature.output.as_ref().unwrap())){Ok(value)=>value,Err(fault)=>return fail(fault,job)};
  let selected=match Reference::fresh(){Ok(value)=>value,Err(_)=>return fail(invalid("remote Ref allocation failed"),job)};
  let payload=match contract.encode_message(handler,u128::from(selected.parts()[2]),&arguments[1..]){Ok(bytes) if bytes.len()<=rpc::MAX_BODY=>bytes,_=>return fail(invalid("remote request encoding/size limit"),job)};
  let mut options=owner.remote_options(job.effect.execution_options());options.cancel=None;
  let start=Arc::new(AtomicU8::new(0));let receipt=StartReceipt{state:Arc::clone(&start),committed:false};
  self.inbox(job.caller).pending+=1;
  match job.effect.encode_result(Some(value(selected))){
   Ok(reply)=>ready.push_back(Ready{reply:Some(reply),_permit:job.permit.clone(),receipt:None,reference:None,start:Some(receipt),watch:None,link_exit:None}),
   Err((fault,effect,_))=>{effect.fail(fault);drop(receipt);},
  }
  // Dispatch starts only after the Ref result was committed to the VM.
  self.request_starts.insert((job.caller,selected),Arc::clone(&start));
  self.requests.push(Request{caller:job.caller,reference:selected,actor:contract.actor_type_id,handler,
   work:Work::Remote{binding,plan:Arc::clone(plan),payload:Some(payload),pending:None,options},_permit:job.permit,bytes:Some(bytes),start});Ok(())
 }
 pub(super) fn sweep_lookups(&mut self,owner:&Owner,ready:&mut VecDeque<Ready>){
  let mut keep=Vec::new();
  for mut lookup in std::mem::take(&mut self.lookups){
   if !owner.actor_live(lookup.caller)||!lookup.effect.is_pending(){continue;}
   let found=match lookup.pending.poll(){Ok(None)=>{keep.push(lookup);continue},Ok(Some(completion))=>completion.into_result(),Err(error)=>Err(error)};
   let found=match found{
    Ok(rpc::Answer::Found(binding)) if matches!(lookup.kind,LookupResult::Import)=>self.import_bindings(owner,vec![binding]).map(|mut values|values.remove(0)),
    Ok(rpc::Answer::Members(bindings)) if matches!(lookup.kind,LookupResult::Members)=>self.import_bindings(owner,bindings).map(|elements|Value::Vector{capacity:elements.len(),elements:elements.into()}),
    Ok(rpc::Answer::Stopped(value)|rpc::Answer::GroupChanged(value)) if matches!(lookup.kind,LookupResult::Boolean)=>Ok(Value::Bool(value)),
    Ok(rpc::Answer::Rejected(reason))=>Err(reason),Ok(_)=>Err("unexpected remote lookup response".into()),Err(error)=>Err(error.to_string()),
   };
   let reply=match found{Ok(value)=>Value::Ok(Box::new(value)),Err(reason)=>Value::Err(Box::new(Value::Text(reason)))};
   result(lookup.effect,Some(reply),lookup.permit,ready);
  }self.lookups=keep;
  let mut keep_ctrl=Vec::new();
  for op in std::mem::take(&mut self.control_ops){
   if !owner.actor_live(op.caller)||!op.effect.is_pending(){continue;}
   match op.rx.try_recv(){
    Err(std::sync::mpsc::TryRecvError::Empty)=>{keep_ctrl.push(op);}
    Err(std::sync::mpsc::TryRecvError::Disconnected)=>{
     result(op.effect,Some(Value::Err(Box::new(Value::Text("node maintenance has stopped".into())))),op.permit,ready);
    }
    Ok(Ok(ok))=>{
     result(op.effect,Some(Value::Ok(Box::new(Value::Bool(ok)))),op.permit,ready);
    }
    Ok(Err(msg))=>{
     result(op.effect,Some(Value::Err(Box::new(Value::Text(msg)))),op.permit,ready);
    }
   }
  }
  self.control_ops=keep_ctrl;
 }
 fn import_bindings(&mut self,owner:&Owner,bindings:Vec<rpc::Binding>)->Result<Vec<Value>,String>{
  if let Some(first)=bindings.first(){self.imports.retain(|_,old|old.peer!=first.peer||old.connection_id==first.connection_id);}
  if self.imports.len()+bindings.len()>4096{if let Some(remote)=&self.remote{self.imports.retain(|_,old|remote.binding_live(old));}}
  let actions={
   let known=self.imports.iter().map(|(id,binding)|(binding,*id)).collect::<HashMap<_,_>>();
   bindings.into_iter().map(|binding|{let id=known.get(&binding).copied();(binding,id)}).collect::<Vec<_>>()
  };
  let count=actions.iter().filter(|(_,id)|id.is_none()).count();
  if self.next_import.checked_add(count as u64).is_none(){return Err("remote import capacity reached".into());}
  let mut values=Vec::with_capacity(actions.len());
  for(binding,id)in actions{
   let id=if let Some(id)=id{id}else{let id=self.next_import;self.next_import+=1;self.imports.insert(id,binding);id};
   values.push(Value::Record(vec![Value::U64(owner.domain()),Value::U64(id)]));
  }Ok(values)
 }
}
