//! Bounded, explicitly polled Host ingress for signed Actor sync and
//! native Async Handler messages. The pump never blocks an Actor worker,
//! executes a network callback inline, or creates a background thread.
//! Its poll budget bounds how much Host control work occurs per turn.
use std::collections::{VecDeque,HashSet};
use std::sync::Arc;
use std::time::Duration;
use cel_app::{BoundCallReceipt,CallError,GuestError};
use cel_async_host::{AsyncSession,HostError,ReplyPort};
use cel_async_vm::AwaitRequest;
use cel_effects_executor::EffectHandle;
use cel_runtime::Runtime;
use cel_schema::{Value,decode,Error as SchemaError};
use cel_timer::TimerService;
use cel_wire::{WireEnvelope,WireResponse,ResponseStatus,ResponseError};
use super::{
    actor_router::{RoutedActorRef,RoutedActorMessage,PendingAsyncRoute,
        WireRouteReject,WirePacketReject},
    Error,
};

#[derive(Debug)]
pub enum RouteCompletionError{
    Sync(CallError),
    Start(Error),
    Native(HostError),
    Decode(SchemaError),
}
#[derive(Debug)]
pub struct RouteCompletion{
    pub actor_type_id:u128,
    pub request_id:u128,
    pub handler_id:u32,
    pub client_schema_version:u32,
    pub outcome:Result<Value,RouteCompletionError>,
}
impl RouteCompletion{
    /// Public error mapping is intentionally stable and information-
    /// minimal. Private native/Host diagnostics belong in server logs,
    /// NOT in untrusted wire response payloads.
    /// Encode an authenticated transport's public response. On a
    /// response-body size overflow, emit a small INTERNAL response
    /// with identical request identity rather than dropping the only
    /// reply a client is waiting for. This does NOT retry execution.
    pub fn into_encoded_response(self)->Result<Vec<u8>,ResponseError>{
        let mut response=self.into_wire_response();
        match cel_wire::response::encode(&response){
            Ok(bytes)=>Ok(bytes),
            Err(ResponseError::TooLarge)=>{
                response.status=ResponseStatus::Internal;
                response.value=Value::Null;
                cel_wire::response::encode(&response)
            }
            Err(error)=>Err(error)
        }
    }
    pub fn into_wire_response(self)->WireResponse{
        let (status,value)=match self.outcome{
            Ok(value)=>(ResponseStatus::Ok,value),
            Err(RouteCompletionError::Sync(CallError::Full))|
            Err(RouteCompletionError::Native(HostError::MailboxFull|
                HostError::EffectQueueFull))=>(ResponseStatus::Overloaded,Value::Null),
            Err(RouteCompletionError::Sync(CallError::Guest(
                GuestError::Version|GuestError::StateConflict|
                GuestError::ReplayConflict|GuestError::ReplayResultUnavailable
            )))=>(ResponseStatus::Conflict,Value::Null),
            Err(RouteCompletionError::Sync(CallError::Guest(GuestError::Rejected)))=>
                (ResponseStatus::Rejected,Value::Null),
            Err(RouteCompletionError::Sync(CallError::Closed|
                CallError::Stopped|CallError::Timeout))|
            Err(RouteCompletionError::Native(HostError::ActorClosed|
                HostError::RuntimeStopped|HostError::CompletionTimeout))=>
                (ResponseStatus::Cancelled,Value::Null),
            Err(_)=>(ResponseStatus::Internal,Value::Null),
        };
        WireResponse{
            actor_type_id:self.actor_type_id,
            client_schema_version:self.client_schema_version,
            handler_id:self.handler_id,request_id:self.request_id,
            status,value
        }
    }
}
/// Each completed request owns either a canonical wire frame or a
/// bounded response-encoding failure, with its correlation ID intact.
/// The caller is responsible for transport framing and backpressure.
pub struct EncodedRouteCompletion{
    pub request_id:u128,
    pub encoded:Result<Vec<u8>,ResponseError>,
}
// Kept inline for the same reason as RoutedActorMessage: one value per
// in-flight request, and boxing would allocate on every admission.
#[allow(clippy::large_enum_variant)]
enum InFlightState{
    Sync(BoundCallReceipt),
    Admission(PendingAsyncRoute),
    Native(AsyncSession),
}
struct InFlight{
    actor_type_id:u128,
    request_id:u128,
    handler_id:u32,
    client_schema_version:u32,
    state:InFlightState,
}
/// Host-specific bounded ingress facade: call send_wire/send_packet and
/// poll(max_steps) from an event-loop thread. No task makes progress
/// without Host polls EXCEPT the existing Actor scheduler and dedicated
/// Effect workers. Dropping the pump cancels its owned native sessions.
pub struct ActorRoutePump<'a,F>
where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
    sender:RoutedActorRef<'a>,
    runtime:&'a Runtime,
    effects:EffectHandle,
    timers:Arc<TimerService>,
    effect:Arc<F>,
    timeout:Duration,
    continuation_mailbox:usize,
    reductions_per_turn:u32,
    capacity:usize,
    inflight:VecDeque<InFlight>,
    /// Only in-flight request IDs: this is a local duplicate guard,
    /// NOT persistent exactly-once/durable replay protection.
    pending_ids:HashSet<u128>,
}
impl<'a,F> ActorRoutePump<'a,F>
where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
    pub fn new(
        sender:RoutedActorRef<'a>,runtime:&'a Runtime,
        effects:EffectHandle,timers:Arc<TimerService>,
        effect:F,capacity:usize,timeout:Duration,
        continuation_mailbox:usize,reductions_per_turn:u32,
    )->Result<Self,&'static str>{
        if capacity==0||timeout.is_zero()||
           continuation_mailbox==0||reductions_per_turn==0{
            return Err("Actor route pump capacity, timeout, mailbox and budget must be nonzero");
        }
        Ok(Self{
            sender,runtime,effects,timers,effect:Arc::new(effect),
            timeout,continuation_mailbox,reductions_per_turn,
            capacity,inflight:VecDeque::new(),
            pending_ids:HashSet::new(),
        })
    }
    pub fn active(&self)->usize{self.inflight.len()}
    /// True while the original request may still complete asynchronously.
    /// Do not perform external reconciliation against a live operation.
    pub fn contains_request(&self,request_id:u128)->bool{
        self.pending_ids.contains(&request_id)
    }
    pub fn capacity(&self)->usize{self.capacity}
    pub fn is_full(&self)->bool{self.inflight.len()>=self.capacity}
    pub fn send_wire(&mut self,wire:WireEnvelope)
    ->Result<(),WireRouteReject>{
        if self.is_full(){
            return Err(WireRouteReject{
                reason:Error::Async("Actor route pump at capacity".into()),
                original:wire
            });
        }
        if self.pending_ids.contains(&wire.request_id){
            return Err(WireRouteReject{
                reason:Error::Async(
                    "duplicate in-flight Actor wire request_id".into()
                ),original:wire
            });
        }
        let route=self.sender.send_wire(wire)?;
        self.push(route);
        Ok(())
    }
    pub fn send_packet(&mut self,packet:Vec<u8>)
    ->Result<(),WirePacketReject>{
        if self.is_full(){
            return Err(WirePacketReject{
                reason:Error::Async("Actor route pump at capacity".into()),
                original:packet
            });
        }
        // Parse once, then use the same checked wire admission as
        // send_wire. Any failure preserves EXACT original packet bytes.
        let wire=cel_wire::decode(&packet).map_err(|e|WirePacketReject{
            reason:Error::Wire(format!("wire decode: {e:?}")),
            original:packet.clone(),
        })?;
        self.send_wire(wire).map_err(|rejection|WirePacketReject{
            reason:rejection.reason,original:packet
        })
    }
    fn push(&mut self,route:super::RoutedWireMessage){
        // No in-flight duplicate has survived the caller's check.
        self.pending_ids.insert(route.request_id);
        let state=match route.route{
            RoutedActorMessage::Synchronous(receipt)=>InFlightState::Sync(receipt),
            RoutedActorMessage::Asynchronous(pending)=>InFlightState::Admission(pending),
        };
        self.inflight.push_back(InFlight{
            actor_type_id:route.actor_type_id,
            request_id:route.request_id,handler_id:route.handler_id,
            client_schema_version:route.client_schema_version,state
        });
    }
    /// Visit at most `max_steps` pending entries once each, round-robin.
    /// A running await never stalls later senders. Results transfer
    /// immediately to the caller (no unbounded completion backlog).
    /// A returned completion leaves the pump and releases its slot.
    pub fn poll(&mut self,max_steps:usize)->Vec<RouteCompletion>{
        let rounds=self.inflight.len().min(max_steps);
        let mut done=Vec::new();
        for _ in 0..rounds{
            let Some(mut item)=self.inflight.pop_front() else{break};
            let (next,completed):(
                Option<InFlightState>,
                Option<Result<Value,RouteCompletionError>>
            )=match item.state{
                InFlightState::Sync(receipt)=>{
                    match receipt.try_result(){
                        Ok(Some(value))=>(None,Some(Ok(value))),
                        Ok(None)=>(Some(InFlightState::Sync(receipt)),None),
                        Err(e)=>(None,Some(Err(RouteCompletionError::Sync(e)))),
                    }
                }
                InFlightState::Admission(mut pending)=>{
                    let effect=Arc::clone(&self.effect);
                    match pending.try_start_offloaded_timed(
                        self.sender_releases(),self.runtime,
                        self.effects.clone(),Arc::clone(&self.timers),
                        self.timeout,self.continuation_mailbox,
                        self.reductions_per_turn,
                        move |request,port|(effect)(request,port),
                    ){
                        Ok(Some(session))=>(Some(InFlightState::Native(session)),None),
                        Ok(None)=>(Some(InFlightState::Admission(pending)),None),
                        Err(error)=>(None,Some(Err(RouteCompletionError::Start(error)))),
                    }
                }
                InFlightState::Native(session)=>{
                    match session.try_result(){
                        Ok(Some(bytes))=>(None,Some(
                            decode(&bytes).map_err(RouteCompletionError::Decode)
                        )),
                        Ok(None)=>(Some(InFlightState::Native(session)),None),
                        Err(error)=>(None,Some(Err(RouteCompletionError::Native(error)))),
                    }
                }
            };
            if let Some(state)=next{
                item.state=state;
                self.inflight.push_back(item);
            }else if let Some(outcome)=completed{
                self.pending_ids.remove(&item.request_id);
                done.push(RouteCompletion{
                    actor_type_id:item.actor_type_id,
                    request_id:item.request_id,handler_id:item.handler_id,
                    client_schema_version:item.client_schema_version,outcome,
                });
            }
        }
        done
    }
    /// Turn up to max_steps completed requests into canonical Actor
    /// response frames. The Host sends these bytes over its authenticated
    /// transport; an oversized result returns ResponseError::TooLarge
    /// rather than emitting an invalid/truncated response frame.
    pub fn poll_frames(&mut self,max_steps:usize)->Vec<EncodedRouteCompletion>{
        self.poll(max_steps).into_iter().map(|result|{
            let id=result.request_id;
            EncodedRouteCompletion{
                request_id:id,
                encoded:result.into_encoded_response()
            }
        }).collect()
    }
    pub(crate) fn sender_releases(&self)->&super::ReleaseManager{
        self.sender.releases()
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
    use cel_effects_executor::EffectExecutor;
    use cel_schema::{Field,Kind,Schema,AsyncActorSnapshotContract,AsyncActorDirectory};
    use super::super::{ReleaseManager,Prepared,ReleaseInfo};

    #[test]
    fn oversized_result_emits_public_error_with_original_correlation_id(){
        let event=RouteCompletion{
            actor_type_id:44,request_id:u128::MAX-4,
            handler_id:9,client_schema_version:7,
            outcome:Ok(Value::Bytes(vec![77u8;cel_wire::MAX_FRAME]))
        };
        let bytes=event.into_encoded_response().unwrap();
        let result=cel_wire::response::decode(&bytes).unwrap();
        assert_eq!(result.request_id,u128::MAX-4);
        assert_eq!(result.actor_type_id,44);
        assert_eq!(result.handler_id,9);
        assert_eq!(result.client_schema_version,7);
        assert_eq!(result.status,ResponseStatus::Internal);
        assert_eq!(result.value,Value::Null);
    }
    #[test]
    fn unified_pump_keeps_wire_request_ids_and_enforces_capacity(){
        let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!(
            "cel-route-pump-{}-{nonce}",std::process::id()
        ));
        let signer=SigningKey::from_bytes(&[118u8;32]);
        let releases=ReleaseManager::open(&root,HashMap::from([
            ("test".into(),signer.verifying_key())
        ]),"x86_64-unknown-linux-gnu".into(),0,4).unwrap();
        let schema=Schema{type_id:80,version:1,fields:vec![
            Field{id:1,name:"total".into(),kind:Kind::U64,
                default:Some(Value::U64(0))}
        ]};
        let id=[188u8;32];
        let code=Arc::new(CodeImage::new(188,id,1,()));
        releases.lifetimes.register(Arc::clone(&code)).unwrap();
        let program=Arc::new(GuestProgram::new(
            Arc::clone(&code),schema.clone(),|_,_,_|Ok(Value::U64(77))
        ).unwrap());
        let runtime=Runtime::new(1,8).unwrap();
        let actor=spawn(&runtime,8,Arc::clone(&program),
            Value::Record(BTreeMap::new())).unwrap();
        for handler in [7,8]{
            releases.wire_registry.register(80,handler,Schema{
                type_id:80,version:1,fields:vec![
                    Field{id:1,name:"value".into(),kind:Kind::U64,
                        default:None}
                ]
            }).unwrap();
        }
        let directory=AsyncActorDirectory{handlers:vec![
            AsyncActorSnapshotContract{
                actor_type_id:80,schema_version:1,message_id:8,
                qualified_handler:"Counter.Await".into(),
                state_fields:vec![(1,Kind::U64)],
                argument_types:vec![Kind::U64],
            }
        ]}.encode(&schema).unwrap();
        {
            let mut state=super::super::lock(&releases.state);
            state.active=Some(id);
            state.images.insert(id,Prepared{
   catalog:None,
                info:ReleaseInfo{release_id:id,version:188,
                    release_counter:1,state_schema:1,active:true},
                code,program,async_contract:Some(directory),async_patch:None,migration_source:None
            });
        }
        let mut executor=EffectExecutor::new(1,2).unwrap();
        let timers=Arc::new(TimerService::start(4));
        let sender=releases.bind_actor(&actor);
        let mut pump=ActorRoutePump::new(sender,&runtime,
            executor.handle(),timers,|_,_|panic!("sync only"),
            1,Duration::from_secs(10),4,8).unwrap();
        let first=WireEnvelope{actor_type_id:80,schema_version:1,
            handler_id:7,request_id:900,
            arguments:Value::Record(BTreeMap::from([
                (1,Value::U64(2))
            ]))};
        pump.send_wire(first.clone()).unwrap();
        let second=WireEnvelope{request_id:901,..first};
        let rejected=pump.send_wire(second.clone()).err().unwrap();
        assert_eq!(rejected.original,second);
        let rejected_packet=cel_wire::encode(&second).unwrap();
        let rejected=pump.send_packet(rejected_packet.clone()).err().unwrap();
        assert_eq!(rejected.original,rejected_packet);
        assert_eq!(pump.active(),1);
        let deadline=Instant::now()+Duration::from_secs(2);
        loop{
            let done=pump.poll(1);
            if let Some(result)=done.into_iter().next(){
                assert_eq!(result.request_id,900);
                assert!(matches!(result.outcome,Ok(Value::U64(77))));
                break;
            }
            assert!(Instant::now()<deadline);
            std::thread::yield_now();
        }
        assert_eq!(pump.active(),0);
        // Same pump also recognizes a signed Async Handler, then
        // handles a NativeCode-less test fixture as a reported START
        // error; it must refund the reserved continuation credit.
        let async_wire=WireEnvelope{
            actor_type_id:80,schema_version:1,handler_id:8,request_id:902,
            arguments:Value::Record(BTreeMap::from([
                (1,Value::U64(3))
            ])),
        };
        pump.send_wire(async_wire).unwrap();
        let deadline=Instant::now()+Duration::from_secs(2);
        loop{
            if let Some(event)=pump.poll(1).into_iter().next(){
                assert_eq!(event.request_id,902);
                assert!(matches!(event.outcome,
                    Err(RouteCompletionError::Start(_))));
                break;
            }
            assert!(Instant::now()<deadline);
            std::thread::yield_now();
        }
        assert_eq!(pump.active(),0);
        assert_eq!(releases.actor_async_stats().active,0);
        drop(pump);
        // In-flight dedup is bounded to one Actor route pump; once a
        // terminal completion has been delivered the request key is
        // removed. It does NOT claim persistent exactly-once I/O.
        let mut response_pump=ActorRoutePump::new(
            releases.bind_actor(&actor),&runtime,executor.handle(),
            Arc::new(TimerService::start(4)),
            |_,_|panic!("sync response requires no effect"),
            2,Duration::from_secs(10),4,8
        ).unwrap();
        let request=WireEnvelope{
            actor_type_id:80,schema_version:1,handler_id:7,
            request_id:0x1234_5678_9abc_def0_u128,
            arguments:Value::Record(BTreeMap::from([
                (1,Value::U64(9))
            ])),
        };
        response_pump.send_wire(request.clone()).unwrap();
        let rejected=response_pump.send_wire(request.clone()).err().unwrap();
        assert_eq!(rejected.original,request);
        assert_eq!(response_pump.active(),1);
        let deadline=Instant::now()+Duration::from_secs(2);
        loop{
            let responses=response_pump.poll_frames(2);
            if let Some(reply)=responses.into_iter().next(){
                assert_eq!(reply.request_id,request.request_id);
                let decoded=cel_wire::response::decode(
                    &reply.encoded.unwrap()
                ).unwrap();
                assert_eq!(decoded.actor_type_id,80);
                assert_eq!(decoded.handler_id,7);
                assert_eq!(decoded.request_id,request.request_id);
                assert_eq!(decoded.client_schema_version,1);
                assert_eq!(decoded.status,ResponseStatus::Ok);
                assert_eq!(decoded.value,Value::U64(77));
                break;
            }
            assert!(Instant::now()<deadline);
            std::thread::yield_now();
        }
        assert_eq!(response_pump.active(),0);
        response_pump.send_wire(request.clone()).unwrap();
        assert_eq!(response_pump.active(),1);
        drop(response_pump);
        executor.shutdown();
        drop(actor);
        drop(runtime);
        drop(releases);
        let _=std::fs::remove_dir_all(root);
    }
}
