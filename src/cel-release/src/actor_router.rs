//! Signed Actor message routing at the Host ingress boundary.
//!
//! A synchronous handler stays a normal, ordered Actor mailbox
//! execution turn. An asynchronous handler instead enqueues a
//! SNAPSHOT TURN into that same mailbox; a Host poller starts the
//! signed GuestAsyncV1 only after the snapshot turn is acknowledged.
//! This prevents a preceding sync message from being skipped when
//! starting an asynchronous continuation.
use cel_app::{
    BoundCallReceipt,CallError,GuestActorSnapshot,GuestError,SnapshotReceipt,StateTicket,VersionedActorRef
};
use cel_async_host::{AsyncSession,ReplyPort};
use cel_async_vm::AwaitRequest;
use cel_runtime::Runtime;
use cel_effects_executor::EffectHandle;
use cel_timer::TimerService;
use cel_lifecycle::RetainReason;
use std::sync::Arc;
use std::time::Duration;
use cel_schema::{
    AsyncActorDirectory,AsyncActorSnapshotContract,Value
};
use cel_wire::WireEnvelope;
use super::{Error,ReleaseManager,AsyncCommitSession,AsyncPermit};

/// Parent-linked native sessions must have a detachable exit watch.
/// The watch's callback holds only a Weak child address; when the child
/// terminates the session's control state drops the subscription.
/// A parent exiting during registration fires the callback immediately.
pub(crate) fn link_parent_exit(
 actor:&VersionedActorRef,session:AsyncSession
)->Result<AsyncSession,Error>{
 let session=session.cancel_when_dropped();
 let callback=session.responder().cancel_on_parent_exit();
 let watch=actor.watch_exit_callback(callback).map_err(|e|{
  Error::Async(format!("parent Actor exit watcher admission: {e:?}"))
 })?;
 session.retain_parent_exit_link(watch);
 Ok(session)
}
pub struct RouteReject{
    pub reason:Error,
    /// Original Value is always retained when an Actor mailbox
    /// admission fails; Host may retry without reconstructing bytes.
    pub original:Value,
}
impl std::fmt::Debug for RouteReject{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.debug_struct("RouteReject").field("reason",&self.reason)
            .field("original",&self.original).finish()
    }
}
// Variants differ by ~272 bytes because the synchronous path carries the
// bound receipt inline. Boxing it would add an allocation on the per-message
// hot path; the router keeps one enum value per in-flight message only.
#[allow(clippy::large_enum_variant)]
pub enum RoutedActorMessage{
    /// Actor executes the synchronous handler in its mailbox turn.
    Synchronous(BoundCallReceipt),
    /// Async snapshot was queued; poll from a dedicated Host worker.
    Asynchronous(PendingAsyncRoute),
}
/// Host-facing ActorRef: a single `send()` entry automatically selects
/// synchronous or asynchronous execution by the SIGNED prepared release
/// method directory, never by untrusted message names.
///
/// This facade does not alter legacy VersionedActorRef::send semantics.
/// Callers must retain the returned receipt/route and poll it; there
/// is no hidden background worker or unbounded internal queue.
#[derive(Clone)]
pub struct RoutedActorRef<'a>{
    releases:&'a ReleaseManager,
    actor:VersionedActorRef,
}
impl<'a> RoutedActorRef<'a>{
    pub fn actor(&self)->&VersionedActorRef{&self.actor}
    pub(crate) fn releases(&self)->&'a ReleaseManager{self.releases}
    pub fn send(&self,message:Value)
    ->Result<RoutedActorMessage,RouteReject>{
        self.releases.route_actor_message(&self.actor,message)
    }
    /// Decode and adapt a client wire message under its original
    /// Actor release, preserving request_id for response correlation.
    /// Mailbox-full errors return the original WireEnvelope unchanged.
    pub fn send_wire(&self,wire:WireEnvelope)
    ->Result<RoutedWireMessage,WireRouteReject>{
        self.releases.route_actor_wire(&self.actor,wire)
    }
    /// Network ingress convenience. Both decoding failures and Actor
    /// mailbox backpressure retain the EXACT original frame bytes
    /// instead of reconstructing a possibly different wire packet.
    pub fn send_packet(&self,packet:Vec<u8>)
    ->Result<RoutedWireMessage,WirePacketReject>{
        let wire=cel_wire::decode(&packet).map_err(|e|WirePacketReject{
            reason:Error::Wire(format!("wire decode: {e:?}")),
            original:packet.clone(),
        })?;
        self.send_wire(wire).map_err(|rejection|WirePacketReject{
            reason:rejection.reason,original:packet,
        })
    }
}
pub struct RoutedWireMessage{
    pub actor_type_id:u128,
    pub request_id:u128,
    pub handler_id:u32,
    pub client_schema_version:u32,
    pub route:RoutedActorMessage,
}
pub struct WireRouteReject{
    pub reason:Error,
    pub original:WireEnvelope,
}
/// Preserve exact ingress bytes across decode, schema, release-fence
/// and mailbox-admission failures. The caller chooses retry/overload;
/// the Runtime never silently retries a possibly accepted send.
pub struct WirePacketReject{
    pub reason:Error,
    pub original:Vec<u8>,
}
impl std::fmt::Debug for WirePacketReject{
 fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
  f.debug_struct("WirePacketReject").field("reason",&self.reason)
    .field("frame_len",&self.original.len()).finish()
 }
}
impl std::fmt::Debug for WireRouteReject{
 fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
  f.debug_struct("WireRouteReject").field("reason",&self.reason)
    .field("original",&self.original).finish()
 }
}
/// An Async Actor snapshot admission is NOT the native continuation
/// itself. Poll after the mailbox has serialized earlier messages,
/// then bind to the matching prepared old CodeImage.
pub struct PendingAsyncRoute{
    actor:VersionedActorRef,
    expected_release:[u8;32],
    release_bound:bool,
    message:Value,
    snapshot:Option<SnapshotReceipt>,
    snapshot_ready:Option<GuestActorSnapshot>,
    /// Retained through mailbox admission; transferred into the native
    /// effect callback lifetime after START. An abandoned pending route
    /// drops this permit immediately, freeing the pending quota.
    permit:Option<AsyncPermit>,
    terminal:bool,
}
impl PendingAsyncRoute{
    pub fn message(&self)->&Value{&self.message}
    pub fn expected_release(&self)->[u8;32]{self.expected_release}
    /// Allocated monotonic ID, present only while this route has not
    /// already started. Never fabricate zero or reuse a released ID.
    pub fn instance(&self)->Option<u32>{
        self.permit.as_ref().map(|permit|permit.instance())
    }
    fn ready_ticket(&mut self)->Result<Option<StateTicket>,Error>{
        if self.terminal{
            return Err(Error::Async(
                "asynchronous Actor route has already been consumed".into()
            ));
        }
        if let Some(snapshot)=&self.snapshot_ready{return Ok(Some(snapshot.ticket.clone()));}
        let Some(receipt)=self.snapshot.as_ref() else{
            return Err(Error::Async("missing async Actor snapshot receipt".into()));
        };
        let result=receipt.try_pinned_result().map_err(|e|
            Error::Async(format!("Actor snapshot mailbox turn: {e:?}"))
        )?;
        let Some(snapshot)=result else{return Ok(None);};
        let ticket=snapshot.ticket.clone();
        self.snapshot.take();
        if self.release_bound&&ticket.release_id!=self.expected_release{
            self.terminal=true;
            return Err(Error::Async("Actor release changed during async mailbox admission".into()));
        }
        self.snapshot_ready=Some(snapshot);
        Ok(Some(ticket))
    }
    pub fn try_start<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        instance:u32,mailbox_capacity:usize,budget:u32,effect:F,
    )->Result<Option<AsyncSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
        if self.permit.as_ref().map(|permit|permit.instance())!=Some(instance){
            return Err(Error::Async("native Actor instance ID must match the reserved admission".into()));
        }
        let Some(ticket)=self.ready_ticket()? else{return Ok(None);};
        let id=self.actor.id();
        let handle=cel_abi::ActorHandle{
            slot:id.slot,generation:id.generation
        };
        // After a native start, the quota MUST stay held until the
        // machine has actually terminated, even if the caller drops
        // its AsyncSession receiver early. The async Host owns its
        // callback closure through the terminal Actor turn.
        let permit=self.permit.take().expect("validated permit");
        let guarded_effect=move |request,reply|{
            let _lifetime=&permit;
            effect(request,reply);
        };
        self.terminal=true;
        let result=releases.spawn_native_actor_snapshot(
            runtime,ticket.release_id,handle,&ticket,&self.message,
            instance,mailbox_capacity,budget,guarded_effect
        ).and_then(|session|link_parent_exit(&self.actor,session).map(Some));
        self.snapshot_ready.take();
        result
    }
    /// Same routed, mailbox-ordered ticket is used for the deferred
    /// CAS commit after native await. Never re-snapshot a completed
    /// continuation under another release or state revision.
    pub fn try_start_for_commit<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        instance:u32,mailbox_capacity:usize,budget:u32,effect:F,
    )->Result<Option<AsyncCommitSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
        if self.permit.as_ref().map(|permit|permit.instance())!=Some(instance){
            return Err(Error::Async("native Actor instance ID must match the reserved admission".into()));
        }
        let Some(ticket)=self.ready_ticket()? else{return Ok(None);};
        let lease=match self.actor.try_begin_async_commit(&ticket){
            Ok(Some(lease))=>lease,
            Ok(None)=>return Ok(None),
            Err(GuestError::StateConflict) if !self.release_bound=>{
                // Its old snapshot ran, but this request has started no
                // effects. Requeue the snapshot using the verified
                // compatibility epoch before running the new Handler.
                let previous=self.snapshot_ready.as_ref().expect("ready routed snapshot");
                match self.actor.refresh_routed_snapshot(previous){
                    Ok(receipt)=>{
                        self.snapshot_ready.take();
                        self.snapshot=Some(receipt);
                    }
                    Err(CallError::Full)=>{},
                    Err(CallError::Closed) if self.actor.pause_requested()=>{},
                    Err(error)=>return Err(Error::Async(format!("refresh async Actor snapshot: {error:?}"))),
                }
                return Ok(None);
            }
            Err(error)=>return Err(error.into()),
        };
        let id=self.actor.id();
        let handle=cel_abi::ActorHandle{
            slot:id.slot,generation:id.generation
        };
        let permit=self.permit.take().expect("validated permit");
        let guarded_effect=move |request,reply|{
            let _lifetime=&permit;
            effect(request,reply);
        };
        self.terminal=true;
        let session=releases.spawn_native_actor_snapshot(
            runtime,ticket.release_id,handle,&ticket,&self.message,
            instance,mailbox_capacity,budget,guarded_effect
        );
        self.snapshot_ready.take();
        let session=session?;
        let session=link_parent_exit(&self.actor,session)?;
        let handler_id=super::async_commit_message_id(&self.message)?;
        Ok(Some(AsyncCommitSession::new(
            self.actor.clone(),ticket,session,handler_id,lease
        )))
    }
    /// Native Actor effect execution with enforced global/per-Actor
    /// callback credits and dedicated bounded workers.
    ///
    /// The continuation Actor scheduler only reserves a credit and
    /// enqueues the callback. A full worker pool, full credit pool
    /// or panicking callback cancels the corresponding continuation;
    /// the callback itself NEVER runs inline on the scheduler.
    pub fn try_start_offloaded<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        pool:EffectHandle,mailbox_capacity:usize,budget:u32,effect:F
    )->Result<Option<AsyncSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
        // A queued Effect belongs to the originating Actor incarnation.
        // Recheck the parent immediately BEFORE external I/O begins.
        // Offloaded callbacks may still execute AFTER the waiting
        // continuation has timed out and released its own ImagePin.
        // Every worker task must retain a separate Callback pin from
        // the original signed CodeImage until the task AND its captured
        // native drop glue have been destroyed.
        let Some(ticket)=self.ready_ticket()? else{return Ok(None);};
        let callback_pin=releases.pin_code(
            ticket.release_id,RetainReason::Callback
        )?;
        let actor=self.actor.clone();
        let linked=move |request,reply:ReplyPort|{
            let _keep_native=&callback_pin;
            if actor.is_closed(){let _=reply.cancel();}
            else{effect(request,reply);}
        };
        let offloaded=releases.effect_admission.offloaded(
            self.actor.id(),pool,linked
        );
        self.try_start_allocated(
            releases,runtime,mailbox_capacity,budget,offloaded
        )
    }
    /// Same offloaded Effect policy, retaining StateTicket for
    /// mailbox CAS after the native continuation has completed.
    pub fn try_start_for_commit_offloaded<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        pool:EffectHandle,mailbox_capacity:usize,budget:u32,effect:F
    )->Result<Option<AsyncCommitSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
        // A queued Effect belongs to the originating Actor incarnation.
        // Recheck the parent immediately BEFORE external I/O begins.
        // Offloaded callbacks may still execute AFTER the waiting
        // continuation has timed out and released its own ImagePin.
        // Every worker task must retain a separate Callback pin from
        // the original signed CodeImage until the task AND its captured
        // native drop glue have been destroyed.
        let Some(ticket)=self.ready_ticket()? else{return Ok(None);};
        let callback_pin=releases.pin_code(
            ticket.release_id,RetainReason::Callback
        )?;
        let actor=self.actor.clone();
        let linked=move |request,reply:ReplyPort|{
            let _keep_native=&callback_pin;
            if actor.is_closed(){let _=reply.cancel();}
            else{effect(request,reply);}
        };
        let offloaded=releases.effect_admission.offloaded(
            self.actor.id(),pool,linked
        );
        self.try_start_for_commit_allocated(
            releases,runtime,mailbox_capacity,budget,offloaded
        )
    }
    /// Offloaded Host effect plus a deadline that begins on the
    /// first await's execution admission, BEFORE the worker dequeues
    /// the external call. Late replies are rejected by request_id.
    ///
    /// This timeout is a continuation deadline, not forceful OS-I/O
    /// interruption; blocking drivers need their own real deadlines.
    pub fn try_start_offloaded_timed<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        pool:EffectHandle,timers:Arc<TimerService>,deadline:Duration,
        mailbox_capacity:usize,budget:u32,effect:F
    )->Result<Option<AsyncSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
        // Offloaded callbacks may still execute AFTER the waiting
        // continuation has timed out and released its own ImagePin.
        // Every worker task must retain a separate Callback pin from
        // the original signed CodeImage until the task AND its captured
        // native drop glue have been destroyed.
        let Some(ticket)=self.ready_ticket()? else{return Ok(None);};
        let callback_pin=releases.pin_code(
            ticket.release_id,RetainReason::Callback
        )?;
        let actor=self.actor.clone();
        let linked=move |request,reply:ReplyPort|{
            let _keep_native=&callback_pin;
            if actor.is_closed(){let _=reply.cancel();}
            else{effect(request,reply);}
        };
        let offloaded=releases.effect_admission.offloaded_with_timeout(
            self.actor.id(),pool,timers,deadline,linked
        );
        self.try_start_allocated(
            releases,runtime,mailbox_capacity,budget,offloaded
        )
    }
    pub fn try_start_for_commit_offloaded_timed<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        pool:EffectHandle,timers:Arc<TimerService>,deadline:Duration,
        mailbox_capacity:usize,budget:u32,effect:F
    )->Result<Option<AsyncCommitSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+Sync+'static{
        // Offloaded callbacks may still execute AFTER the waiting
        // continuation has timed out and released its own ImagePin.
        // Every worker task must retain a separate Callback pin from
        // the original signed CodeImage until the task AND its captured
        // native drop glue have been destroyed.
        let Some(ticket)=self.ready_ticket()? else{return Ok(None);};
        let callback_pin=releases.pin_code(
            ticket.release_id,RetainReason::Callback
        )?;
        let actor=self.actor.clone();
        let linked=move |request,reply:ReplyPort|{
            let _keep_native=&callback_pin;
            if actor.is_closed(){let _=reply.cancel();}
            else{effect(request,reply);}
        };
        let offloaded=releases.effect_admission.offloaded_with_timeout(
            self.actor.id(),pool,timers,deadline,linked
        );
        self.try_start_for_commit_allocated(
            releases,runtime,mailbox_capacity,budget,offloaded
        )
    }
    /// Cancel a queued-but-NOT-STARTED async routing request.
    /// This abandons the snapshot receiver and frees its capacity
    /// permit immediately. The already-queued Actor snapshot mailbox
    /// turn may still execute (it only reads state, never invokes an
    /// effect). Allocated instance IDs remain permanently consumed.
    pub fn cancel_pending(&mut self)->Result<(),Error>{
        if self.terminal{
            return Err(Error::Async("async Actor route already consumed".into()));
        }
        self.terminal=true;
        self.snapshot.take();
        self.snapshot_ready.take();
        self.permit.take();
        Ok(())
    }
    /// Preferred start path: the Host never supplies or guesses an
    /// instance ID, so two concurrent Async Handlers cannot collide.
    pub fn try_start_allocated<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        mailbox_capacity:usize,budget:u32,effect:F
    )->Result<Option<AsyncSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
        let instance=self.instance().ok_or_else(||Error::Async(
            "native Actor route has no remaining instance reservation".into()
        ))?;
        self.try_start(releases,runtime,instance,mailbox_capacity,budget,effect)
    }
    pub fn try_start_for_commit_allocated<F>(
        &mut self,releases:&ReleaseManager,runtime:&Runtime,
        mailbox_capacity:usize,budget:u32,effect:F
    )->Result<Option<AsyncCommitSession>,Error>
    where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
        let instance=self.instance().ok_or_else(||Error::Async(
            "native Actor route has no remaining instance reservation".into()
        ))?;
        self.try_start_for_commit(releases,runtime,instance,mailbox_capacity,budget,effect)
    }
}
/// Classify only against an Ed25519-verified Prepared release.
/// Ordinary invalid/unknown MethodIds fall through to the sync
/// guest, which rejects unsupported calls with its normal ABI.
/// Corrupt metadata must fail closed rather than route to sync.
fn is_async_method(metadata:Option<&[u8]>,message:&Value)->Result<bool,Error>{
    let Some(metadata)=metadata else{return Ok(false);};
    let Value::Record(fields)=message else{return Ok(false);};
    let Some(Value::U64(raw))=fields.get(&0) else{return Ok(false);};
    let Ok(method)=u32::try_from(*raw) else{return Ok(false);};
    if let Ok(directory)=AsyncActorDirectory::decode(metadata){
        return Ok(directory.handlers.iter().any(|h|h.message_id==method));
    }
    let single=AsyncActorSnapshotContract::decode(metadata)
        .map_err(|e|Error::Async(format!(
            "prepared Actor async manifest is invalid: {e:?}"
        )))?;
    Ok(single.message_id==method)
}
impl ReleaseManager{
    /// Bind the normal Host message sender to one Actor; the same
    /// `send` API covers both GuestV1 and signed GuestAsyncV1 routes.
    pub fn bind_actor<'a>(&'a self,actor:&VersionedActorRef)->RoutedActorRef<'a>{
        RoutedActorRef{releases:self,actor:actor.clone()}
    }
    /// Versioned wire ingress: never silently label an adapted message
    /// with a different Actor release if migration races conversion.
    pub fn route_actor_wire(
        &self,actor:&VersionedActorRef,wire:WireEnvelope
    )->Result<RoutedWireMessage,WireRouteReject>{
        let ticket=actor.snapshot_ticket().map_err(|reason|WireRouteReject{
            reason:Error::Guest(reason),original:wire.clone(),
        })?;
        let release=ticket.release_id;
        let canonical=self.wire_registry.adapt_to_guest(
            &wire,ticket.schema_version,ticket.actor_type_id
        ).map_err(|reason|WireRouteReject{
            reason:Error::Wire(format!("{reason:?}")),original:wire.clone(),
        })?;
        // Re-snapshot and fence EXACT release identity after adaptation.
        // A migration between wire decode and mailbox enqueue must
        // result in an explicit rejection, not a wrong-version call.
        let route=self.route_actor_message_fenced(
            actor,canonical,Some(release)
        ).map_err(|rejection|WireRouteReject{
            reason:rejection.reason,original:wire.clone(),
        })?;
        Ok(RoutedWireMessage{
            actor_type_id:wire.actor_type_id,
            request_id:wire.request_id,
            handler_id:wire.handler_id,
            client_schema_version:wire.schema_version,
            route,
        })
    }
    /// Route a canonical Actor Value through an explicit Host ingress.
    ///
    /// The signed prepared release selects sync or async. Compatibility
    /// checks at the mailbox turn allow local routes to cross a group
    /// cutover. Async routes start from the release in their snapshot.
    /// Wire ingress carries an exact release fence for durable intents.
    ///
    /// This method is nonblocking. A caller MUST poll the returned
    /// Synchronous receipt or Asynchronous PendingAsyncRoute; a
    /// successful return does NOT mean a Handler has finished.
    ///
    /// This is opt-in Host routing; it does not change the semantics
    /// of VersionedActorRef::send and cannot bypass its Actor mailbox.
    pub fn route_actor_message(
        &self,actor:&VersionedActorRef,message:Value
    )->Result<RoutedActorMessage,RouteReject>{
        self.route_actor_message_fenced(actor,message,None)
    }
    fn route_actor_message_fenced(
        &self,actor:&VersionedActorRef,message:Value,
        required_release:Option<[u8;32]>
    )->Result<RoutedActorMessage,RouteReject>{
        let ticket=actor.snapshot_ticket().map_err(|e|RouteReject{
            reason:Error::Guest(e),original:message.clone(),
        })?;
        if required_release.is_some_and(|id|id!=ticket.release_id){
            return Err(RouteReject{
                reason:Error::Async(
                    "Actor release changed during versioned wire adaptation".into()
                ),
                original:message,
            });
        }
        let classified=(||{
            let state=super::lock(&self.state);
            let entry=state.images.get(&ticket.release_id)
                .ok_or(Error::NotPrepared)?;
            if !super::ticket_matches_release(
                &ticket,ticket.release_id,&entry.program.schema
            ){
                return Err(Error::Async(
                    "Actor release/type/schema mismatch during routing".into()
                ));
            }
            is_async_method(entry.async_contract.as_deref(),&message)
        })().map_err(|reason|RouteReject{
            reason,original:message.clone()
        })?;
        if classified{
            // Reserve BEFORE queuing the snapshot so a saturated Host
            // cannot accumulate unbounded pending Actor routes.
            let permit=self.async_admission.reserve(actor.id())
                .map_err(|error|RouteReject{
                    reason:Error::Async(format!(
                        "Actor async quota admission: {error:?}"
                    )),
                    original:message.clone(),
                })?;
            let receipt=if required_release.is_some(){actor.submit_snapshot()}
                else{actor.submit_routed_snapshot(ticket.release_id)}.map_err(|error|RouteReject{
                reason:Error::Async(format!(
                    "async Actor mailbox admission: {error:?}"
                )),
                original:message.clone(),
            })?;
            Ok(RoutedActorMessage::Asynchronous(PendingAsyncRoute{
                actor:actor.clone(),expected_release:ticket.release_id,
                release_bound:required_release.is_some(),
                message,snapshot:Some(receipt),snapshot_ready:None,
                permit:Some(permit),terminal:false
            }))
        }else{
            let receipt=if required_release.is_some(){actor.submit_release_bound(ticket.release_id,message.clone())}
                else{actor.submit_routed_call(ticket.release_id,message.clone())}.map_err(|error|RouteReject{
                    reason:Error::Async(format!(
                        "synchronous Actor mailbox admission: {error:?}"
                    )),
                    original:message,
                })?;
            Ok(RoutedActorMessage::Synchronous(receipt))
        }
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use cel_schema::{Field,Kind,Schema};
    use std::collections::BTreeMap;
    fn fixtures()->(Schema,Vec<u8>,Value,Value){
        let schema=Schema{type_id:91,version:2,fields:vec![
            Field{id:1,name:"n".into(),kind:Kind::U64,
                default:Some(Value::U64(0))}
        ]};
        let descriptor=|id,name:&str|AsyncActorSnapshotContract{
            actor_type_id:91,schema_version:2,
            message_id:id,qualified_handler:format!("A.{name}"),
            state_fields:vec![(1,Kind::U64)],
            argument_types:vec![Kind::U64],
        };
        let directory=AsyncActorDirectory{
            handlers:vec![descriptor(4,"Quote"),descriptor(5,"Audit")]
        }.encode(&schema).unwrap();
        let async_message=Value::Record(BTreeMap::from([
            (0,Value::U64(5)),(1,Value::U64(3))
        ]));
        let sync_message=Value::Record(BTreeMap::from([
            (0,Value::U64(1)),(1,Value::U64(3))
        ]));
        (schema,directory,async_message,sync_message)
    }
    #[test]
    fn signed_directory_routing_distinguishes_sync_and_async_methods(){
        let (_,directory,async_message,sync_message)=fixtures();
        assert_eq!(is_async_method(Some(&directory),&async_message),Ok(true));
        assert_eq!(is_async_method(Some(&directory),&sync_message),Ok(false));
        assert_eq!(is_async_method(None,&async_message),Ok(false));
        assert!(is_async_method(Some(b"tampered"),&async_message).is_err());
    }

    #[test]
    fn signed_async_route_reserves_quota_before_mailbox_and_refunds_on_drop(){
        use std::sync::Arc;
        use std::collections::HashMap;
        use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
        use ed25519_dalek::SigningKey;
        use cel_app::{GuestProgram,spawn};
        use cel_code_lifetime::CodeImage;
        use super::super::{Prepared,ReleaseInfo};
        let nonce=SystemTime::now().duration_since(UNIX_EPOCH)
            .unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!(
            "cel-async-route-{}-{nonce}",std::process::id()
        ));
        let signer=SigningKey::from_bytes(&[119u8;32]);
        let keys=HashMap::from([
            ("router".into(),signer.verifying_key())
        ]);
        let releases=ReleaseManager::open(&root,keys,
            "x86_64-unknown-linux-gnu".into(),0,4).unwrap();
        releases.set_actor_async_limits(1,1).unwrap();
        let (schema,manifest,message,_)=fixtures();
        releases.wire_registry.register(
            schema.type_id,5,Schema{
                type_id:schema.type_id,version:schema.version,
                fields:vec![Field{
                    id:1,name:"amount".into(),kind:Kind::U64,default:None
                }]
            }
        ).unwrap();
        let id=[217u8;32];
        let code=Arc::new(CodeImage::new(1,id,schema.version,()));
        releases.lifetimes.register(Arc::clone(&code)).unwrap();
        let program=Arc::new(GuestProgram::new(
            Arc::clone(&code),schema,|_,_,_|Ok(Value::Null)
        ).unwrap());
        let runtime=Runtime::new(1,4).unwrap();
        let actor=spawn(&runtime,8,Arc::clone(&program),
            Value::Record(BTreeMap::new())).unwrap();
        {
            let mut state=super::super::lock(&releases.state);
            state.active=Some(id);
            state.images.insert(id,Prepared{
   catalog:None,
                info:ReleaseInfo{release_id:id,version:1,
                    release_counter:1,state_schema:2,active:true},
                code,program,async_contract:Some(manifest),async_patch:None,migration_source:None,
            });
        }
        let sender=releases.bind_actor(&actor);
        let first=sender.send(message.clone()).unwrap();
        let mut pending=match first{
            RoutedActorMessage::Asynchronous(pending)=>pending,
            RoutedActorMessage::Synchronous(_)=>panic!("wrong dispatch"),
        };
        let instance=pending.instance().unwrap();
        assert_ne!(instance,0);
        let rejection=sender.send(message.clone());
        let Err(rejection)=rejection else{panic!("quota bypass")};
        assert_eq!(rejection.original,message);
        assert_eq!(releases.actor_async_stats().active,1);
        pending.cancel_pending().unwrap();
        assert_eq!(pending.instance(),None);
        assert_eq!(releases.actor_async_stats().active,0);
        assert!(pending.cancel_pending().is_err());
        drop(pending);
        let wire=WireEnvelope{
            actor_type_id:91,schema_version:2,handler_id:5,
            request_id:601,arguments:Value::Record(BTreeMap::from([
                (1,Value::U64(3))
            ])),
        };
        let packet=cel_wire::encode(&wire).unwrap();
        let corrupted={
            let mut bytes=packet.clone();
            let index=bytes.len()-1;
            bytes[index]^=1;
            bytes
        };
        let rejected=sender.send_packet(corrupted.clone()).err()
            .expect("corrupted packet rejected before Actor mailbox");
        assert_eq!(rejected.original,corrupted);
        let RoutedWireMessage{request_id,route,..}=sender.send_wire(wire.clone()).unwrap();
        assert_eq!(request_id,601);
        let mut pending=match route{
            RoutedActorMessage::Asynchronous(pending)=>pending,
            RoutedActorMessage::Synchronous(_)=>panic!("expected signed async route"),
        };
        assert_eq!(pending.message(),&message);
        pending.cancel_pending().unwrap();
        let bytes=cel_wire::encode(&wire).unwrap();
        let routed=sender.send_packet(bytes).unwrap();
        assert_eq!(routed.request_id,601);
        let mut received=match routed.route{
            RoutedActorMessage::Asynchronous(p)=>p,
            RoutedActorMessage::Synchronous(_)=>panic!("wire packet route"),
        };
        assert_eq!(received.message(),&message);
        received.cancel_pending().unwrap();
        let forged=WireEnvelope{actor_type_id:99,..wire.clone()};
        let error=sender.send_wire(forged.clone()).err()
            .expect("wire actor type mismatch must fail");
        assert_eq!(error.original,forged);
        let second=sender.send(message).unwrap();
        let mut pending=match second{
            RoutedActorMessage::Asynchronous(pending)=>pending,
            RoutedActorMessage::Synchronous(_)=>panic!("wrong dispatch"),
        };
        assert!(pending.instance().unwrap()>instance);
        assert!(pending.try_start(&releases,&runtime,instance,4,4,|_,_|{})
            .is_err(),"stale caller instance must not bypass reservation");
        let deadline=Instant::now()+Duration::from_secs(2);
        loop{
            match pending.try_start_allocated(&releases,&runtime,4,4,|_,_|{}){
                Ok(None)=>{
                    assert!(Instant::now()<deadline);
                    std::thread::yield_now();
                }
                Err(_)=>break, // no native CodeImage loaded in fixture
                Ok(Some(_))=>panic!("fake native CodeImage executed"),
            }
        }
        assert_eq!(releases.actor_async_stats().active,0);
        drop((actor,releases,runtime));
        let _=std::fs::remove_dir_all(root);
    }
    #[test]
    fn legacy_signed_single_handler_remains_supported(){
        let (schema,_,message,_)=fixtures();
        let legacy=AsyncActorSnapshotContract{
            actor_type_id:91,schema_version:2,message_id:5,
            qualified_handler:"A.Audit".into(),
            state_fields:vec![(1,Kind::U64)],
            argument_types:vec![Kind::U64],
        }.encode().unwrap();
        assert!(schema.validate_definition().is_ok());
        assert_eq!(is_async_method(Some(&legacy),&message),Ok(true));
    }
}
