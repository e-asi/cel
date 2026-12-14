//! Opt-in bounded Actor route pump with fsync-backed request/reply
//! replay. It never auto-retries an IntentLogged external Effect.
//! External Actor identities, signed release admission and provider
//! idempotency still need Host policy and authenticated transport.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use cel_app::{VersionedActorRef,GuestError};
use cel_async_host::ReplyPort;
use cel_async_vm::AwaitRequest;
use cel_effects_executor::EffectHandle;
use cel_runtime::Runtime;
use cel_timer::TimerService;
use cel_wire::{WireEnvelope,WireResponse};
use super::{
 ActorRoutePump,RoutedActorRef,
 DurableWireGate,WireGateAdmission,WireGateError,DispatchedWireIntent,
 ExistingWireRequest,ReconciliationContext,ReconcileError,
 Error,
};

pub enum DurableIngress{
 /// Request was accepted into the bounded Actor route pump.
 Admitted,
 /// Previously fsync-committed reply: send these SAME bytes to the
 /// authenticated client WITHOUT re-executing native code.
 Replay(Vec<u8>),
 /// Dispatch may already have occurred; reconciliation is mandatory.
 Uncertain,
}
#[derive(Debug)]
pub enum DurableIngressError{
 Full,Wire(cel_wire::Error),Actor(GuestError),
 Preflight(Error),Journal(WireGateError),
 /// IntentLogged has ALREADY been persisted. The Host must not
 /// retry this request; investigate possible mailbox/Effect execution.
 DispatchUncertain(Error),
}
#[derive(Debug)]
pub struct DurableIngressReject{
 pub reason:DurableIngressError,
 pub original:WireEnvelope,
}
#[derive(Debug)]
pub struct DurablePacketReject{
 pub reason:DurableIngressError,
 pub original:Vec<u8>,
}
pub enum DurableResult{
 /// Response is durably synced before being made available to network.
 Replied{request_id:u128,packet:Vec<u8>},
 /// A dispatched request failed, completion could not be committed,
 /// or an effect may have occurred. NO automatic replay allowed.
 Uncertain{request_id:u128},
}
/// A bound per-Actor Host pump. Both the ephemeral route pump and its
/// durable gate share the same stable actor identity at this Host
/// boundary; the Actor's process-local ID must not serve as ActorKey.
pub struct DurableActorRoutePump<'a,F>
where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
 actor:VersionedActorRef,
 gate:DurableWireGate,
 pump:ActorRoutePump<'a,F>,
 dispatched:HashMap<u128,DispatchedWireIntent>,
}
impl<'a,F> DurableActorRoutePump<'a,F>
where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
 pub fn new(
  sender:RoutedActorRef<'a>,gate:DurableWireGate,
  runtime:&'a Runtime,effects:EffectHandle,
  timers:Arc<TimerService>,effect:F,
  capacity:usize,timeout:Duration,
  continuation_mailbox:usize,reductions_per_turn:u32,
 )->Result<Self,&'static str>{
  let actor=sender.actor().clone();
  let pump=ActorRoutePump::new(
   sender,runtime,effects,timers,effect,capacity,timeout,
   continuation_mailbox,reductions_per_turn
  )?;
  Ok(Self{actor,gate,pump,dispatched:HashMap::new()})
 }
 pub fn active(&self)->usize{self.pump.active()}
 /// Current configured provider epoch identity, not a guarantee of
 /// continued lease validity. Native Effect providers must enforce it.
 pub fn owner_epoch(&self)->Option<cel_inbox::OwnerEpoch>{
  self.gate.owner_epoch()
 }
 /// An authoritative Provider result may settle an uncertain request
 /// only after the original Host request is no longer in flight.
 /// The verifier must validate external evidence for this exact
 /// Actor identity, release, request and effect idempotency key.
 pub fn reconcile_with<E>(
  &self,wire:&WireEnvelope,response:&WireResponse,evidence:&[u8],
  verify:impl FnOnce(&ReconciliationContext,&[u8],&WireResponse)->Result<(),E>
 )->Result<Vec<u8>,ReconcileError<E>>{
  if self.pump.contains_request(wire.request_id)||
     self.dispatched.contains_key(&wire.request_id){
   return Err(ReconcileError::Active);
  }
  self.gate.reconcile_with(wire,response,evidence,verify)
 }
 pub fn pending_reconciliation(&self)->Vec<cel_inbox::RequestKey>{
  self.gate.pending_reconciliation()
 }
 /// Deterministic bounded recovery scan; process exactly these ORIGINAL
 /// journal contexts with an independently authenticated provider.
 pub fn pending_reconciliation_page(
  &self,after_request_id:u128,limit:usize
 )->Vec<ReconciliationContext>{
  self.gate.pending_reconciliation_page(after_request_id,limit)
 }
 // The reject variant carries the full envelope back so the Host can
 // retry or fail the exact request; boxing would add an allocation per
 // rejected durable ingress.
 #[allow(clippy::result_large_err)]
 pub fn send_wire(
  &mut self,wire:WireEnvelope
 )->Result<DurableIngress,DurableIngressReject>{
  // A known committed response or uncertain request consumes NO Actor
  // admission credit and needs NO current signed native CodeImage.
  // Replaying exact committed bytes remains possible during an upgrade
  // or while the execution queue is saturated. The Host MUST already
  // have authenticated/authorized the stable Actor identity.
  let existing=self.gate.lookup_existing(&wire).map_err(|e|
   DurableIngressReject{
    reason:DurableIngressError::Journal(e),original:wire.clone()
   }
  )?;
  match existing{
   Some(ExistingWireRequest::Committed{packet,..})=>
    return Ok(DurableIngress::Replay(packet)),
   Some(ExistingWireRequest::Uncertain{..})=>
    return Ok(DurableIngress::Uncertain),
   Some(ExistingWireRequest::Prepared{..})|None=>{}
  }
  // A new/Prepared request still needs Actor capacity BEFORE any
  // irreversible intent fsync. Only then inspect live release/schema.
  if self.pump.is_full(){
   return Err(DurableIngressReject{
    reason:DurableIngressError::Full,original:wire
   });
  }
  let ticket=self.actor.snapshot_ticket().map_err(|e|DurableIngressReject{
   reason:DurableIngressError::Actor(e),original:wire.clone()
  })?;
  if wire.actor_type_id!=ticket.actor_type_id{
   return Err(DurableIngressReject{
    reason:DurableIngressError::Journal(
     WireGateError::InvalidIdentity
    ),original:wire
   });
  }
  // Verify the original signed PREPARED CodeImage and the typed
  // client wire schema BEFORE writing any irreversible journal state.
  // A malformed request must never pollute the fsynced IntentLog.
  let release=self.pump.sender_releases();
  let verified_prepared={
   let state=super::lock(&release.state);
   state.images.get(&ticket.release_id)
    .filter(|entry|super::ticket_matches_release(
     &ticket,ticket.release_id,&entry.program.schema
    ))
    .is_some()
  };
  if !verified_prepared{
   return Err(DurableIngressReject{
    reason:DurableIngressError::Preflight(Error::NotPrepared),
    original:wire
   });
  }
  if let Err(error)=release.wire_registry.adapt_to_guest(
   &wire,ticket.schema_version,ticket.actor_type_id
  ){
   return Err(DurableIngressReject{
    reason:DurableIngressError::Wire(error),original:wire
   });
  }
  // Gate's SHA fingerprint includes Handler ID/schema/args and this
  // exact signed prepared CodeImage identity. Recovery is fail-closed.
  let admission=self.gate.admit(ticket.release_id,&wire)
   .map_err(|e|DurableIngressReject{
    reason:DurableIngressError::Journal(e),original:wire.clone()
   })?;
  match admission{
   WireGateAdmission::Committed(reply)=>Ok(DurableIngress::Replay(reply)),
   WireGateAdmission::Uncertain=>Ok(DurableIngress::Uncertain),
   WireGateAdmission::New(intent)|WireGateAdmission::Prepared(intent)=>{
    // This fsync MUST precede actor mailbox admission. Crashes
    // between intent logging and admission become conservative
    // Uncertain, not an unsafe automatic rerun.
    let dispatched=intent.mark_dispatched().map_err(|e|
     DurableIngressReject{
      reason:DurableIngressError::Journal(e),original:wire.clone()
     }
    )?;
    let id=dispatched.key().request_id;
    match self.pump.send_wire(wire){
     Ok(())=>{
      self.dispatched.insert(id,dispatched);
      Ok(DurableIngress::Admitted)
     }
     Err(error)=>Err(DurableIngressReject{
      reason:DurableIngressError::DispatchUncertain(error.reason),
      original:error.original
     })
    }
   }
  }
 }
 pub fn send_packet(
  &mut self,packet:Vec<u8>
 )->Result<DurableIngress,DurablePacketReject>{
  // Decode before checking saturation: committed responses are always
  // replayable without taking a capacity slot.
  let wire=cel_wire::decode(&packet).map_err(|e|
   DurablePacketReject{
    reason:DurableIngressError::Wire(e),
    original:packet.clone()
   }
  )?;
  self.send_wire(wire).map_err(|e|DurablePacketReject{
   reason:e.reason,original:packet
  })
 }
 /// Poll each in-flight request at most once per Host turn. A known
 /// successful result MUST be durably completed before returned as a
 /// client packet. All other results stay IntentLogged/Uncertain;
 /// never pretend that an error rolls back external side effects.
 pub fn poll(&mut self,max_steps:usize)->Vec<DurableResult>{
  let mut responses=Vec::new();
  for completed in self.pump.poll(max_steps){
   let request_id=completed.request_id;
   let Some(intent)=self.dispatched.remove(&request_id) else{
    // A completed request without its original durable intent
    // cannot be safely delivered as a claimed durable reply.
    responses.push(DurableResult::Uncertain{request_id});
    continue;
   };
   if completed.outcome.is_err(){
    responses.push(DurableResult::Uncertain{request_id});
    continue;
   }
   let response=completed.into_wire_response();
   match intent.complete(&response){
    Ok(packet)=>responses.push(DurableResult::Replied{request_id,packet}),
    Err(_)=>responses.push(DurableResult::Uncertain{request_id}),
   }
  }
  responses
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use std::collections::{BTreeMap,HashMap};
 use std::time::{Instant,SystemTime,UNIX_EPOCH};
 use ed25519_dalek::SigningKey;
 use cel_app::{GuestProgram,spawn};
 use cel_code_lifetime::CodeImage;
 use cel_inbox::{ActorKey,DurableInbox};
 use cel_effects_executor::EffectExecutor;
 use cel_schema::{Field,Kind,Schema,Value};
 use cel_wire::ResponseStatus;
 use super::super::{ReleaseManager,Prepared,ReleaseInfo};

 #[test]
 fn durable_actor_route_commits_sync_response_then_replays_without_second_dispatch(){
  let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
  let root=std::env::temp_dir().join(format!(
   "cel-durable-route-{}-{nonce}",std::process::id()
  ));
  std::fs::create_dir_all(&root).unwrap();
  let inbox_path=root.join("wire.journal");
  let releases=ReleaseManager::open(&root,HashMap::from([
   ("test".into(),SigningKey::from_bytes(&[111u8;32]).verifying_key())
  ]),"x86_64-unknown-linux-gnu".into(),0,4).unwrap();
  let schema=Schema{type_id:81,version:1,fields:vec![
   Field{id:1,name:"total".into(),kind:Kind::U64,
    default:Some(Value::U64(0))}
  ]};
  let id=[180u8;32];
  let code=Arc::new(CodeImage::new(180,id,1,()));
  releases.lifetimes.register(Arc::clone(&code)).unwrap();
  let program=Arc::new(GuestProgram::new(
   Arc::clone(&code),schema.clone(),|_,_,_|Ok(Value::U64(101))
  ).unwrap());
  let runtime=Runtime::new(1,8).unwrap();
  let actor=spawn(&runtime,8,Arc::clone(&program),
   Value::Record(BTreeMap::new())).unwrap();
  releases.wire_registry.register(81,2,Schema{
   type_id:81,version:1,fields:vec![Field{
    id:1,name:"value".into(),kind:Kind::U64,default:None
   }]
  }).unwrap();
  {
   let mut state=super::super::lock(&releases.state);
   state.active=Some(id);
   state.images.insert(id,Prepared{
   catalog:None,
    info:ReleaseInfo{release_id:id,version:180,
     release_counter:1,state_schema:1,active:true},
    code,program,async_contract:None,async_patch:None,migration_source:None
   });
  }
  let gate=DurableWireGate::new(
   Arc::new(DurableInbox::open(&inbox_path).unwrap()),
   ActorKey{durable_id:500,incarnation:1}
  ).unwrap();
  let mut worker=EffectExecutor::new(1,2).unwrap();
  let mut pump=DurableActorRoutePump::new(
   releases.bind_actor(&actor),gate,&runtime,
   worker.handle(),Arc::new(TimerService::start(4)),|_,_|{},
   1,Duration::from_secs(10),4,8
  ).unwrap();
  let wire=WireEnvelope{
   actor_type_id:81,schema_version:1,handler_id:2,
   request_id:909,arguments:Value::Record(BTreeMap::from([
    (1,Value::U64(3))
   ]))
  };
  assert!(matches!(pump.send_wire(wire.clone()).unwrap(),
   DurableIngress::Admitted));
  let proposed=WireResponse{
   actor_type_id:81,client_schema_version:1,handler_id:2,
   request_id:909,status:ResponseStatus::Ok,value:Value::U64(101)
  };
  assert!(matches!(
   pump.reconcile_with(&wire,&proposed,b"provider-proof",
    |_,_,_|Ok::<(),()>(())
   ),Err(ReconcileError::Active)
  ),"active Host work must not be settled by an external verifier");
  assert!(matches!(pump.send_wire(wire.clone()).unwrap(),
   DurableIngress::Uncertain));
  let collision=WireEnvelope{
   handler_id:20,..wire.clone()
  };
  assert!(matches!(
   pump.send_wire(collision).err().unwrap().reason,
   DurableIngressError::Journal(
    WireGateError::Journal(cel_inbox::Error::Conflict)
   )
  ),"an active request ID with changed body must be a conflict");
  let deadline=Instant::now()+Duration::from_secs(2);
  let committed=loop{
   if let Some(result)=pump.poll(1).into_iter().next(){
    match result{
     DurableResult::Replied{request_id,packet}=>{
      assert_eq!(request_id,909);break packet
     }
     DurableResult::Uncertain{..}=>panic!("known sync outcome lost")
    }
   }
   assert!(Instant::now()<deadline);
   std::thread::yield_now();
  };
  let unknown=WireEnvelope{
   actor_type_id:81,schema_version:1,handler_id:99,
   request_id:999,arguments:Value::Record(BTreeMap::new())
  };
  let error=pump.send_wire(unknown.clone()).err().unwrap();
  assert!(matches!(error.reason,DurableIngressError::Wire(_)));
  assert_eq!(error.original,unknown);
  assert!(pump.pending_reconciliation().is_empty(),
   "invalid wire schema must not create IntentLogged journal entry");
  // Replay does not require spare execution capacity, nor may it
  // cause a second Guest dispatch. The new in-flight entry still
  // consumes the only available slot.
  let pending=WireEnvelope{request_id:910,..wire.clone()};
  assert!(matches!(pump.send_wire(pending).unwrap(),DurableIngress::Admitted));
  assert_eq!(pump.active(),1);
  let replay=pump.send_wire(wire.clone()).unwrap();
  let DurableIngress::Replay(bytes)=replay else{panic!("not replayed");};
  assert_eq!(bytes,committed);
  let blocked=WireEnvelope{request_id:911,..wire.clone()};
  assert!(matches!(pump.send_wire(blocked).err().unwrap().reason,
   DurableIngressError::Full));
  let packet_replay=cel_wire::encode(&wire).unwrap();
  let DurableIngress::Replay(raw)=pump.send_packet(packet_replay).unwrap()
   else{panic!("packet replay lost while full");};
  assert_eq!(raw,committed);
  let decoded=cel_wire::response::decode(&bytes).unwrap();
  assert_eq!(decoded.status,ResponseStatus::Ok);
  assert_eq!(decoded.value,Value::U64(101));
  worker.shutdown();
  drop(pump);
  drop((actor,runtime,releases));
  let _=std::fs::remove_dir_all(root);
 }
}
