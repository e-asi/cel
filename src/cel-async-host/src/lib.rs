//! Actor-driven stackless async execution. No scheduler worker waits for an
//! awaited operation: each resume is a short mailbox turn with a fixed budget.
//! This HOST runs the restricted cel-async-vm plan; it is not the eventual
//! LLVM-generated native continuation ABI.
// Spawn/resume helpers mirror the GuestAsyncV1 frame and effect parameters
// one-to-one so a native guest and a source plan stay interchangeable; the
// argument-count lint is allowed for this crate only.
#![allow(clippy::too_many_arguments)]
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool,Ordering};
use std::any::Any;
use std::time::Duration;
use cel_async_vm::{AwaitRequest, PlanMachine, RequestOutbox};
use cel_code_lifetime::CodeImage;
use cel_lifecycle::{ImagePin,RetainReason};
use cel_coro::{Continuation, Event, Frame, ResumeError, Step, Status};
use cel_abi::ActorHandle;
use cel_native_async::{NativeMachine,NativeOutbox};
use cel_runtime::{ActorDecision, ActorExit, ActorRef, Runtime, RuntimeError, SendError};
use cel_timer::{TimerId,TimerService,TimerError};
use cel_schema::{Value,Schema,AsyncActorSnapshotContract,AsyncActorDirectory,encode};
use cel_inbox::{DurableInbox,ActorKey,RequestKey,Admission,Phase};
use sha2::{Digest,Sha256};
use std::collections::BTreeMap;
use celc_continuation::ContinuationPlan;
use cel_effects_executor::{EffectHandle,SubmitError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    InvalidBudget,
    InvalidCapacity,
    InvalidPinReason,
    Plan(String),
    Runtime(RuntimeError),
    MailboxFull,
    ActorClosed,
    RuntimeStopped,
    Frame(ResumeError),
    Step(String),
    MissingOutbox,
    OutboxMismatch,
    EffectPanicked,
    EffectQueueFull,
    EffectPoolClosed,
    CheckpointUnavailable,
    DurableUncertain,
    Inbox(String),
    CompletionDisconnected,
    CompletionTimeout,
}
impl From<RuntimeError> for HostError {
    fn from(e: RuntimeError) -> Self { Self::Runtime(e) }
}
fn admission<E>(error: SendError<E>) -> HostError {
    match error {
        SendError::Full(_) => HostError::MailboxFull,
        SendError::Closed(_) => HostError::ActorClosed,
        SendError::RuntimeStopped(_) => HostError::RuntimeStopped,
    }
}
enum Command {
    Begin,
    Continue,
    Reply { request_id: u64, bytes: Vec<u8> },
    Timeout { request_id: u64 },
    Cancel,
}
/// Bounded per-continuation control resources. The timer registry owns
/// only Weak TimerService handles, avoiding a timer->ReplyPort->timer
/// reference cycle. Subscriptions are dropped as soon as the native
/// Actor reaches a terminal state, preventing parent watcher leaks.
#[derive(Default)]
struct SessionControls{
 deadlines:Mutex<HashMap<u64,(Weak<TimerService>,TimerId)>>,
 exit_links:Mutex<Vec<Box<dyn Any+Send>>>,
 terminal:AtomicBool,
 /// One continuation waits on at most one request at a time. Keep
 /// the exact last successfully admitted Reply ID to close the race
 /// between a timer being scheduled and registered. Never use >=:
 /// a stray future-ID reply must not suppress another request's timer.
 last_accepted_reply:std::sync::atomic::AtomicU64,
}
impl SessionControls{
 fn finish(&self){
  // Set the flag FIRST: a parent watch being registered between
  // terminal cleanup and publication of ActorExit must not leak.
  self.terminal.store(true,Ordering::Release);
  self.cleanup();
 }
 fn cancel_timeout(&self,id:u64){
  let timer=self.deadlines.lock().unwrap_or_else(|e|e.into_inner()).remove(&id);
  if let Some((service,timer_id))=timer{
   if let Some(service)=service.upgrade(){service.cancel(timer_id);}
  }
 }
 fn cleanup(&self){
  let pending={
   let mut guards=self.deadlines.lock().unwrap_or_else(|e|e.into_inner());
   std::mem::take(&mut *guards)
  };
  for (_, (service,id)) in pending{
   if let Some(service)=service.upgrade(){service.cancel(id);}
  }
  let links={
   let mut guards=self.exit_links.lock().unwrap_or_else(|e|e.into_inner());
   std::mem::take(&mut *guards)
  };
  drop(links);
 }
}
/// A responder may be retained by an independent I/O executor. It only
/// enqueues mailbox messages; it never runs user code inline.
#[derive(Clone)]
pub struct ReplyPort {
    address: Arc<ActorRef<Command>>,
    controls: Arc<SessionControls>,
}
impl ReplyPort {
    pub fn reply(&self, request_id: u64, bytes: Vec<u8>) -> Result<(), HostError> {
        self.address.try_send(Command::Reply { request_id, bytes }).map_err(admission)?;
        // Publish the admitted reply identity BEFORE acquiring the
        // timer-registry lock. Concurrent schedule registration can
        // then see it and cancel the newly-created timer immediately.
        self.controls.last_accepted_reply.store(request_id,Ordering::Release);
        self.controls.cancel_timeout(request_id);
        Ok(())
    }
    pub fn timeout(&self, request_id: u64) -> Result<(), HostError> {
        self.controls.cancel_timeout(request_id);
        self.address.try_send(Command::Timeout { request_id }).map_err(admission)
    }
    pub fn cancel(&self) -> Result<(), HostError> {
        // A queued Cancel is NOT terminal cleanup: keep all Actor
        // parent links and timers until the frame has actually stopped.
        self.address.try_send(Command::Cancel).map_err(admission)
    }
    /// Nonblocking one-shot control signal for a parent Actor exit.
    /// The watcher only captures a Weak continuation reference, not
    /// a strong parent->child cycle. Cancel fallback closes the
    /// private continuation when its mailbox is already full.
    pub fn cancel_on_parent_exit(&self)->impl FnOnce(ActorExit)+Send+'static{
        let weak=Arc::downgrade(&self.address);
        move |_|{
            if let Some(address)=weak.upgrade(){
                if address.try_send(Command::Cancel).is_err(){let _=address.close();}
            }
        }
    }
    /// Tracked, request-scoped deadline. The callback marks the
    /// deadline flag before issuing the Timeout event; ReplyPort::reply
    /// cancels its TimerId as soon as a response was admitted.
    pub fn schedule_tracked_timeout(
        &self,timers:&Arc<TimerService>,request_id:u64,delay:Duration,
        expired:Arc<AtomicBool>
    )->Result<TimerId,TimerError>{
        if self.controls.terminal.load(Ordering::Acquire)
            && self.controls.last_accepted_reply.load(Ordering::Acquire)!=request_id
        {
            return Err(TimerError::Shutdown);
        }
        {
         let guards=self.controls.deadlines.lock()
          .unwrap_or_else(|e|e.into_inner());
         if guards.contains_key(&request_id){return Err(TimerError::Full);}
        }
        let responder=self.clone();
        let fired=Arc::clone(&expired);
        let id=timers.schedule(delay,move||{
            fired.store(true,Ordering::Release);
            let _=responder.timeout(request_id);
        })?;
        let should_cancel={
            let mut guards=self.controls.deadlines.lock()
                .unwrap_or_else(|e|e.into_inner());
            if expired.load(Ordering::Acquire)||
               self.controls.terminal.load(Ordering::Acquire)||
               self.controls.last_accepted_reply.load(Ordering::Acquire)==request_id{
                true
            }else{
                guards.insert(request_id,(Arc::downgrade(timers),id));
                false
            }
        };
        // Timer callbacks may hold native pins and ReplyPorts; never
        // destroy them while holding SessionControls' registry lock.
        if should_cancel{let _=timers.cancel(id);}
        Ok(id)
    }
    pub fn cancel_tracked_timeout(&self,id:u64){
        self.controls.cancel_timeout(id);
    }
    /// Route an await timeout through the shared bounded timer service.
    /// The resulting TimerId should be cancelled after a successful reply,
    /// but a late timeout is also checked against the Frame's request ID.
    pub fn schedule_timeout(
        &self,timers:&TimerService,request_id:u64,delay:Duration
    )->Result<TimerId,TimerError>{
        let responder=self.clone();
        timers.schedule(delay,move||{
            let _=responder.timeout(request_id);
        })
    }
}
pub struct AsyncSession {
    responder: ReplyPort,
    completed: mpsc::Receiver<Result<Vec<u8>, HostError>>,
    /// Existing standalone API preserves its prior explicit-cancel
    /// semantics. Signed Actor router enables best-effort cancellation
    /// when the owner is dropped before its continuation completes.
    cancel_on_drop: bool,
}
impl Drop for AsyncSession {
    fn drop(&mut self) {
        if self.cancel_on_drop && !self.responder.controls.terminal.load(Ordering::Acquire) {
            // Prefer the guest's cooperative Cancel turn. A full or
            // stopped continuation mailbox cannot accept that turn:
            // close this PRIVATE continuation actor directly so it
            // cannot dispatch additional effects after owner loss.
            // External callbacks already running keep their own pins,
            // permits and reply ports until the worker actually exits.
            if self.responder.cancel().is_err() {
                let _ = self.responder.address.close();
            }
        }
    }
}
impl AsyncSession {
    /// Ownership policy for Host-routed asynchronous messages.
    /// Dropping this session REQUESTS cancel, but cannot guarantee
    /// rollback of external effects or immediate quota reclamation.
    pub fn cancel_when_dropped(mut self) -> Self {
        self.cancel_on_drop = true;
        self
    }
    pub fn responder(&self) -> ReplyPort { self.responder.clone() }
    /// Keep a detachable parent exit subscription until the native
    /// continuation actually reaches its terminal cleanup. Dropping
    /// the result receiver must not detach its parent safety link.
    pub fn retain_parent_exit_link(&self,link:Box<dyn Any+Send>){
        let controls=&self.responder.controls;
        let mut guards=controls.exit_links.lock()
            .unwrap_or_else(|e|e.into_inner());
        if controls.terminal.load(Ordering::Acquire)||
           self.responder.address.is_quiescent(){
            drop(guards);drop(link);return;
        }
        guards.push(link);
        drop(guards);
        // A completion could race with registration. Re-check after
        // insertion to avoid leaving a stale parent subscription.
        if controls.terminal.load(Ordering::Acquire)||
           self.responder.address.is_quiescent(){controls.finish();}
    }
    pub fn cancel(&self) -> Result<(), HostError> { self.responder.cancel() }
    /// Poll the owned final outcome without blocking any Actor scheduler
    /// thread. A successful Some consumes the terminal result; callers
    /// must persist the outcome or commit ticket before polling again.
    pub fn try_result(&self) -> Result<Option<Vec<u8>>, HostError> {
        match self.completed.try_recv() {
            Ok(outcome) => outcome.map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(HostError::CompletionDisconnected),
        }
    }
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, HostError> {
        match self.completed.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(HostError::CompletionTimeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(HostError::CompletionDisconnected),
        }
    }
}
fn wake_self(
    self_address: &Arc<Mutex<Weak<ActorRef<Command>>>>,
    command: Command,
) -> Result<(), HostError> {
    let address = self_address.lock()
        .unwrap_or_else(|p| p.into_inner()).upgrade()
        .ok_or(HostError::ActorClosed)?;
    address.try_send(command).map_err(admission)
}
#[derive(Clone,Copy)]
enum StartMode{New,Waiting(u64),Yielded}
#[derive(Clone)]
struct DurableExecution{
 inbox:Arc<DurableInbox>,
 actor:ActorKey,
 release_id:[u8;32],
}
impl DurableExecution{
 fn key(&self,id:u64)->RequestKey{
  RequestKey{actor:self.actor,request_id:id as u128}
 }
 fn digest(request:&AwaitRequest)->Result<[u8;32],HostError>{
  let value=Value::Record(BTreeMap::from([
   (1,Value::Text(request.callee.clone())),
   (2,Value::Array(request.arguments.clone())),
  ]));
  let bytes=encode(&value).map_err(|e|HostError::Inbox(format!("{e:?}")))?;
  Ok(Sha256::digest(bytes).into())
 }
 fn complete(&self,id:u64,bytes:&[u8])->Result<(),HostError>{
  self.inbox.complete(self.key(id),bytes)
   .map_err(|e|HostError::Inbox(format!("{e:?}")))
 }
}
/// Commit the exact awaiting frame and dispatched-intent record BEFORE
/// publishing any external effect. An uncertain already-dispatched request
/// must NOT be automatically retried after a crash.
fn deliver_effect<F>(
 frame:&Frame,context:Option<&DurableExecution>,
 request:AwaitRequest,port:ReplyPort,
 pool:Option<&EffectHandle>,pin:Option<&ImagePin>,
 effect:&Arc<Mutex<F>>,
)->Result<(),HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if let Some(context)=context{
  let checkpoint=frame.checkpoint_waiting()
   .ok_or(HostError::CheckpointUnavailable)?;
  let key=context.key(request.request_id);
  let digest=DurableExecution::digest(&request)?;
  let admitted=context.inbox.prepare(key,context.release_id,digest,&checkpoint)
   .map_err(|e|HostError::Inbox(format!("{e:?}")))?;
  match admitted{
   Admission::Uncertain=>return Err(HostError::DurableUncertain),
   Admission::Committed(response)=>return port.reply(request.request_id,response),
   Admission::New|Admission::Prepared=>{
    context.inbox.mark_dispatched(key)
     .map_err(|e|HostError::Inbox(format!("{e:?}")))?;
   }
  }
 }
 if let Some(pool)=pool{
  let callback=Arc::clone(effect);
  let failure=port.clone();
  let image=frame.code_image();
  // The callback itself can contain native drop glue. Hold this separate
  // pin through both callback execution and final capture destruction,
  // even after the Actor has been cancelled and dropped its own frame.
  let pin=pin.map(|p|p.reclassify(RetainReason::Callback));
  pool.try_submit(move||{
   let result=catch_unwind(AssertUnwindSafe(||{
    let callback_guard=callback.lock().unwrap_or_else(|p|p.into_inner());
    (*callback_guard)(request,port);
   }));
   // Panic payloads can own guest/native destructor glue. Destroy them
   // BEFORE releasing the callback's classified CodeImage pin: otherwise
   // a guest DLL could unload while a panic payload is still dropping.
   let panicked=result.is_err();
   drop(result);
   drop(callback);
   drop(pin);
   drop(image);
   if panicked{
    let _=failure.cancel();
   }
  }).map_err(|error|match error{
   SubmitError::Full=>HostError::EffectQueueFull,
   SubmitError::Closed=>HostError::EffectPoolClosed,
  })
 }else{
  catch_unwind(AssertUnwindSafe(||{
   let callback=effect.lock().unwrap_or_else(|p|p.into_inner());
   (*callback)(request,port)
  })).map_err(|_|HostError::EffectPanicked)
 }
}

trait EffectDrain:Send+'static {
    fn take(&self)->Option<AwaitRequest>;
}
impl EffectDrain for RequestOutbox {
    fn take(&self)->Option<AwaitRequest>{RequestOutbox::take(self)}
}
impl EffectDrain for NativeOutbox {
    fn take(&self)->Option<AwaitRequest>{NativeOutbox::take(self)}
}
/// Start a read-only Actor-snapshot native LLVM continuation.
/// This is a Host admission gate (not a direct Actor state mutation):
/// - manifest must be authenticated with the very same signed release
///   as the GuestAsyncV1 library (the release packager is responsible);
/// - Actor schema, release schema generation, handler ID and argument
///   types are validated BEFORE creating the native machine;
/// - only canonical VALUES enter the START frame, never pointers into
///   the Actor state, mailbox, guest DLL or scheduler.
///
/// The Continuation-classified ImagePin is consumed by spawn_native_pinned
/// and held until completion, failure, cancellation or restored receipt.
pub fn spawn_native_actor_snapshot_pinned<F>(
    runtime:&Runtime,pin:ImagePin,actor:ActorHandle,
    signed_contract:&[u8],schema:&Schema,instance:u32,
    state:&Value,message:&Value,
    mailbox_capacity:usize,reductions_per_turn:u32,effect:F,
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
    if pin.reason()!=RetainReason::Continuation{
        return Err(HostError::InvalidPinReason);
    }
    if pin.code().state_schema!=schema.version{
        return Err(HostError::Plan(
            "native CodeImage schema version differs from Actor snapshot".into()
        ));
    }
    // Multi-handler libraries use an authenticated directory and a
    // tagged START frame. The native dispatcher removes the selector
    // before calling the selected per-handler GuestAsyncV1 bridge.
    // Keep the original single-handler signed manifest supported.
    let frame=if let Ok(directory)=AsyncActorDirectory::decode(signed_contract){
        directory.make_start_frame(schema,instance,state,message)
            .map_err(|e|HostError::Plan(format!(
                "native Actor async method directory admission: {e:?}"
            )))?
    }else{
        let contract=AsyncActorSnapshotContract::decode(signed_contract)
            .map_err(|e|HostError::Plan(format!(
                "invalid native Actor async contract: {e:?}"
            )))?;
        contract.make_start_frame(schema,instance,state,message)
            .map_err(|e|HostError::Plan(format!(
                "native Actor async admission rejected: {e:?}"
            )))?
    };
    spawn_native_pinned(runtime,pin,actor,schema.type_id,
        frame,mailbox_capacity,reductions_per_turn,effect)
}
/// Start an optional trusted-native GuestAsyncV1 continuation under
/// a classified CodeImage pin. The native Guest must implement the
/// pure, serialized resume-frame contract.
pub fn spawn_native_pinned<F>(
    runtime:&Runtime,pin:ImagePin,actor:ActorHandle,type_id:u128,
    initial_frame:Vec<u8>,mailbox_capacity:usize,reductions_per_turn:u32,effect:F,
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
    if pin.reason()!=RetainReason::Continuation{
        return Err(HostError::InvalidPinReason);
    }
    let code=Arc::clone(pin.code());
    let (machine,outbox)=NativeMachine::new(Arc::clone(&code),actor,type_id,initial_frame)
        .map_err(HostError::Plan)?;
    spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
        mailbox_capacity,reductions_per_turn,StartMode::New,None,None,effect)
}
pub fn spawn_native<F>(
    runtime:&Runtime,code:Arc<CodeImage>,actor:ActorHandle,type_id:u128,
    initial_frame:Vec<u8>,mailbox_capacity:usize,reductions_per_turn:u32,effect:F,
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
    let (machine,outbox)=NativeMachine::new(Arc::clone(&code),actor,type_id,initial_frame)
        .map_err(HostError::Plan)?;
    spawn_inner_mode(runtime,code,None,machine,outbox,
        mailbox_capacity,reductions_per_turn,StartMode::New,None,None,effect)
}
/// Start a continuation with explicit typed CodeImage residency. A Caller
/// must obtain the RetainReason::Continuation pin before publishing work.
pub fn spawn_pinned<F>(
    runtime: &Runtime,
    pin: ImagePin,
    plan: Arc<ContinuationPlan>,
    instance: u32,
    arguments: Vec<Value>,
    mailbox_capacity: usize,
    reductions_per_turn: u32,
    effect: F,
) -> Result<AsyncSession, HostError>
where F: Fn(AwaitRequest, ReplyPort) + Send + 'static,
{
    if pin.reason()!=RetainReason::Continuation{
        return Err(HostError::InvalidPinReason);
    }
    let code = Arc::clone(pin.code());
    let (machine,outbox)=PlanMachine::new(plan,instance,arguments)
        .map_err(HostError::Plan)?;
    spawn_inner_mode(runtime, code, Some(pin), machine, outbox,
        mailbox_capacity, reductions_per_turn,StartMode::New,None,None,effect)
}
/// Starts with a strong CodeImage Arc but no classified residency pin.
pub fn spawn<F>(
    runtime: &Runtime,
    code: Arc<CodeImage>,
    plan: Arc<ContinuationPlan>,
    instance: u32,
    arguments: Vec<Value>,
    mailbox_capacity: usize,
    reductions_per_turn: u32,
    effect: F,
) -> Result<AsyncSession, HostError>
where F: Fn(AwaitRequest, ReplyPort) + Send + 'static,
{
    let (machine,outbox)=PlanMachine::new(plan,instance,arguments)
        .map_err(HostError::Plan)?;
    spawn_inner_mode(runtime, code, None, machine, outbox,
        mailbox_capacity, reductions_per_turn,StartMode::New,None,None,effect)
}
/// Durable source continuation: every pending frame and effect intent is
/// fsynced before the nonblocking effect callback is invoked. The supplied
/// ActorKey MUST be a stable fenced identity, not a Runtime-local slot.
pub fn spawn_durable_pinned<F>(
 runtime:&Runtime,pin:ImagePin,actor:ActorKey,
 inbox:Arc<DurableInbox>,plan:Arc<ContinuationPlan>,instance:u32,
 args:Vec<Value>,mailbox_capacity:usize,budget:u32,effect:F,
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{return Err(HostError::InvalidPinReason);}
 let code=Arc::clone(pin.code());
 let ctx=DurableExecution{inbox,actor,release_id:code.release_id};
 let (machine,outbox)=PlanMachine::new(plan,instance,args).map_err(HostError::Plan)?;
 spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
  mailbox_capacity,budget,StartMode::New,Some(ctx),None,effect)
}
/// Same durable barrier for optional native GuestAsyncV1 frames.
pub fn spawn_durable_native_pinned<F>(
 runtime:&Runtime,pin:ImagePin,actor:ActorKey,inbox:Arc<DurableInbox>,
 handle:ActorHandle,type_id:u128,initial_frame:Vec<u8>,
 mailbox_capacity:usize,budget:u32,effect:F,
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{return Err(HostError::InvalidPinReason);}
 let code=Arc::clone(pin.code());
 let ctx=DurableExecution{inbox,actor,release_id:code.release_id};
 let (machine,outbox)=NativeMachine::new(Arc::clone(&code),handle,type_id,initial_frame)
  .map_err(HostError::Plan)?;
 spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
  mailbox_capacity,budget,StartMode::New,Some(ctx),None,effect)
}
/// Offload a source continuation's external effect callback to a bounded
/// worker pool. The Actor scheduler only schedules the task; it does not
/// run potentially blocking user I/O. Backpressure errors are terminal.
pub fn spawn_pinned_offloaded<F>(
 runtime:&Runtime,pin:ImagePin,plan:Arc<ContinuationPlan>,
 instance:u32,arguments:Vec<Value>,mailbox_capacity:usize,
 reductions_per_turn:u32,pool:EffectHandle,effect:F
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{
  return Err(HostError::InvalidPinReason);
 }
 let code=Arc::clone(pin.code());
 let (machine,outbox)=PlanMachine::new(plan,instance,arguments)
  .map_err(HostError::Plan)?;
 spawn_inner_mode(runtime,code,Some(pin),machine,outbox,mailbox_capacity,
  reductions_per_turn,StartMode::New,None,Some(pool),effect)
}
/// Signed native GuestAsyncV1 with offloaded host effects, retaining the
/// exact native CodeImage while the effect is outstanding.
pub fn spawn_native_pinned_offloaded<F>(
 runtime:&Runtime,pin:ImagePin,actor:ActorHandle,type_id:u128,
 initial_frame:Vec<u8>,mailbox_capacity:usize,reductions_per_turn:u32,
 pool:EffectHandle,effect:F
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{
  return Err(HostError::InvalidPinReason);
 }
 let code=Arc::clone(pin.code());
 let (machine,outbox)=NativeMachine::new(Arc::clone(&code),actor,type_id,initial_frame)
  .map_err(HostError::Plan)?;
 spawn_inner_mode(runtime,code,Some(pin),machine,outbox,mailbox_capacity,
  reductions_per_turn,StartMode::New,None,Some(pool),effect)
}
/// Durable variant: both frame and IntentLogged are fsynced BEFORE the
/// offloaded effect is admitted. Failed admission stays conservatively
/// uncertain, because recovery cannot assume the external API was untouched.
pub fn spawn_durable_pinned_offloaded<F>(
 runtime:&Runtime,pin:ImagePin,actor:ActorKey,inbox:Arc<DurableInbox>,
 plan:Arc<ContinuationPlan>,instance:u32,arguments:Vec<Value>,
 mailbox_capacity:usize,reductions_per_turn:u32,
 pool:EffectHandle,effect:F
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{
  return Err(HostError::InvalidPinReason);
 }
 let code=Arc::clone(pin.code());
 let durable=DurableExecution{inbox,actor,release_id:code.release_id};
 let (machine,outbox)=PlanMachine::new(plan,instance,arguments)
  .map_err(HostError::Plan)?;
 spawn_inner_mode(runtime,code,Some(pin),machine,outbox,mailbox_capacity,
  reductions_per_turn,StartMode::New,Some(durable),Some(pool),effect)
}
/// Durable, compiled native GuestAsyncV1 with bounded offloaded effects.
/// The same original signed CodeImage is pinned through the continuation,
/// and each queued callback holds its independent Callback-classified pin.
pub fn spawn_durable_native_pinned_offloaded<F>(
 runtime:&Runtime,pin:ImagePin,actor:ActorKey,inbox:Arc<DurableInbox>,
 handle:ActorHandle,type_id:u128,initial_frame:Vec<u8>,
 mailbox_capacity:usize,budget:u32,pool:EffectHandle,effect:F
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{
  return Err(HostError::InvalidPinReason);
 }
 let code=Arc::clone(pin.code());
 let durable=DurableExecution{inbox,actor,release_id:code.release_id};
 let (machine,outbox)=NativeMachine::new(Arc::clone(&code),
  handle,type_id,initial_frame).map_err(HostError::Plan)?;
 spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
  mailbox_capacity,budget,StartMode::New,Some(durable),
  Some(pool),effect)
}
fn spawn_inner_mode<F,M,O>(
    runtime: &Runtime,
    code: Arc<CodeImage>,
    residency: Option<ImagePin>,
    machine: M,
    outbox: O,
    mailbox_capacity: usize,
    reductions_per_turn: u32,
    start_mode: StartMode,
    durable: Option<DurableExecution>,
    pool: Option<EffectHandle>,
    effect: F,
) -> Result<AsyncSession, HostError>
where
    F: Fn(AwaitRequest, ReplyPort) + Send + 'static,
    M: Continuation,
    O: EffectDrain,
{
    if mailbox_capacity == 0 { return Err(HostError::InvalidCapacity); }
    if reductions_per_turn == 0 { return Err(HostError::InvalidBudget); }
    let self_address: Arc<Mutex<Weak<ActorRef<Command>>>> =
        Arc::new(Mutex::new(Weak::new()));
    let self_weak = Arc::clone(&self_address);
    let (terminal_tx, terminal_rx) = mpsc::sync_channel(1);
    let restored = match start_mode{
        StartMode::New=>Frame::new(code,machine),
        StartMode::Waiting(id)=>Frame::from_waiting(code,machine,id)
            .map_err(HostError::Frame)?,
        StartMode::Yielded=>Frame::from_yielded(code,machine),
    };
    let controls=Arc::new(SessionControls::default());
    let terminal_controls=Arc::clone(&controls);
    let mut effect=Some(Arc::new(Mutex::new(effect)));
    let mut live_frame = Some(restored);
    let mut residency = residency;
    let mut completion = Some(terminal_tx);
    let actor = runtime.spawn(mailbox_capacity, move |command: Command, _| {
        let Some(frame) = live_frame.as_ref() else {
            return ActorDecision::Stop;
        };
        // The reply's durable outcome must commit BEFORE the guest resumes.
        // A storage error leaves an IntentLogged record for reconciliation;
        // the guest must never observe an uncommitted external response.
        if let Some(context)=durable.as_ref(){
            if let Command::Reply{request_id,bytes}=&command{
                if frame.status()==Status::Waiting(*request_id){
                    if let Err(error)=context.complete(*request_id,bytes){
                        live_frame.take();
                        effect.take();
                        terminal_controls.finish();
                        residency.take();
                        if let Some(tx)=completion.take(){let _=tx.send(Err(error));}
                        return ActorDecision::Stop;
                    }
                }
            }
        }
        let event = match command {
            Command::Begin => Event::Start,
            Command::Continue => Event::Continue,
            Command::Reply { request_id, bytes } =>
                Event::Reply { request_id, body: bytes },
            Command::Timeout { request_id } => Event::Timeout { request_id },
            Command::Cancel => Event::Cancel,
        };
        let step = frame.resume(event, reductions_per_turn);
        let next = match step {
            Ok(Step::Yield) => match wake_self(&self_weak, Command::Continue) {
                Ok(()) => None, Err(error) => Some(Err(error)),
            },
            Ok(Step::Waiting { request_id }) => match outbox_request(&outbox, request_id) {
                Err(error) => Some(Err(error)),
                Ok(request) => {
                    let port = self_weak.lock()
                        .unwrap_or_else(|p| p.into_inner()).upgrade()
                        .map(|address| ReplyPort {
                            address,controls:Arc::clone(&terminal_controls)
                        });
                    match port {
                        None => Some(Err(HostError::ActorClosed)),
                        Some(port) => match deliver_effect(
                            frame,durable.as_ref(),request,port,pool.as_ref(),
                             residency.as_ref(),effect.as_ref().expect("active callback")
                        ){
                            Ok(())=>None,
                            Err(error)=>Some(Err(error)),
                        }
                    }
                }
            },
            Ok(Step::Complete(value)) => Some(Ok(value)),
            Ok(Step::Failed(error)) => Some(Err(HostError::Step(error))),
            Err(ResumeError::WrongEvent) => None, // stale or duplicate reply
            Err(error) => Some(Err(HostError::Frame(error))),
        };
        if let Some(outcome) = next {
            // Destroy guest continuation/drop glue while the associated
            // CodeImage guard is still held by the Frame.
            live_frame.take();
            // Callback captures may contain native destructors and MUST be
            // destroyed while the old release residency pin is still held.
            effect.take();
            terminal_controls.finish();
            residency.take(); // any offloaded worker has its own cloned pin
            if let Some(tx) = completion.take() { let _ = tx.send(outcome); }
            ActorDecision::Stop
        } else {
            ActorDecision::Continue
        }
    }).map_err(HostError::Runtime)?;
    let actor = Arc::new(actor);
    // Terminal handler cleanup covers ordinary completion. A private
    // continuation Actor may also be force-closed when Cancel cannot
    // enter a full mailbox. Its quiescent exit notification then
    // releases outstanding timer slots and parent exit subscriptions.
    // Use a Weak control reference to avoid Actor->callback->control
    // cycles and never invoke a blocking watcher on an Actor scheduler.
    let weak_controls=Arc::downgrade(&controls);
    let exit_watch=actor.watch_exit_callback(move |_|{
        if let Some(controls)=weak_controls.upgrade(){controls.finish();}
    }).map_err(|e|HostError::Plan(format!(
        "cannot register private continuation cleanup hook: {e:?}"
    )))?;
    controls.exit_links.lock().unwrap_or_else(|e|e.into_inner())
        .push(Box::new(exit_watch));
    *self_address.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(&actor);
    let port = ReplyPort {
        address: Arc::clone(&actor),controls
    };
    match start_mode{
        StartMode::New=>port.address.try_send(Command::Begin).map_err(admission)?,
        StartMode::Yielded=>port.address.try_send(Command::Continue).map_err(admission)?,
        // A restored wait has already dispatched its effect. Replay would
        // duplicate side effects; only a correlated external reply may resume.
        StartMode::Waiting(_)=>{},
    }
    Ok(AsyncSession {
        responder: port, completed: terminal_rx, cancel_on_drop: false
    })
}
fn outbox_request<O:EffectDrain>(outbox: &O, request_id: u64)
    -> Result<AwaitRequest, HostError>
{
    let request = outbox.take().ok_or(HostError::MissingOutbox)?;
    if request.request_id != request_id {
        return Err(HostError::OutboxMismatch);
    }
    Ok(request)
}
/// Resume a serialized source continuation ONLY against its original
/// compiler plan and signed CodeImage. The caller supplies its pending
/// I/O reply through session.responder(); the awaited effect is not replayed.
pub fn spawn_restored_pinned<F>(
    runtime:&Runtime,pin:ImagePin,plan:Arc<ContinuationPlan>,
    saved_frame:&[u8],mailbox_capacity:usize,
    reductions_per_turn:u32,effect:F
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
    if pin.reason()!=RetainReason::Continuation{
        return Err(HostError::InvalidPinReason);
    }
    let code=Arc::clone(pin.code());
    let (machine,outbox)=PlanMachine::restore(plan,saved_frame)
        .map_err(HostError::Plan)?;
    let mode=match machine.pending_request_id(){
        Some(id)=>StartMode::Waiting(id),
        None if machine.has_started()=>StartMode::Yielded,
        None=>StartMode::New,
    };
    spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
        mailbox_capacity,reductions_per_turn,mode,None,None,effect)
}
/// Attach a previously suspended NATIVE frame from its original CodeImage.
/// The pending ID must originate from the verified saved-frame envelope;
/// a spoofed correlation ID is rejected by the native Guest on resume.
pub fn spawn_native_restored_pinned<F>(
    runtime:&Runtime,pin:ImagePin,actor:ActorHandle,type_id:u128,
    saved_frame:Vec<u8>,pending_request_id:u64,
    mailbox_capacity:usize,reductions_per_turn:u32,effect:F
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
    if pin.reason()!=RetainReason::Continuation{
        return Err(HostError::InvalidPinReason);
    }
    if pending_request_id==0||saved_frame.is_empty(){
        return Err(HostError::Frame(ResumeError::WrongEvent));
    }
    let code=Arc::clone(pin.code());
    let (machine,outbox)=NativeMachine::new(Arc::clone(&code),actor,type_id,saved_frame)
        .map_err(HostError::Plan)?;
    spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
        mailbox_capacity,reductions_per_turn,
        StartMode::Waiting(pending_request_id),None,None,effect)
}
/// Recover a waiting request from the SAME release and exact saved frame.
/// Completed responses are queued back to the Actor without dispatching an
/// external effect. IntentLogged remains pending for external reconciliation.
fn recover_reply(
 context:&DurableExecution,request_id:u64,frame:&[u8]
)->Result<Option<Vec<u8>>,HostError>{
 let entry=context.inbox.find(context.key(request_id))
  .ok_or_else(||HostError::Inbox("durable request record missing".into()))?;
 if entry.release_id!=context.release_id||entry.frame!=frame{
  return Err(HostError::Inbox("durable frame/release identity mismatch".into()));
 }
 match entry.phase{
  Phase::Committed=>entry.response.map(Some)
   .ok_or_else(||HostError::Inbox("committed request missing response".into())),
  Phase::IntentLogged=>Ok(None),
  Phase::Prepared=>Err(HostError::Inbox(
   "prepared effect has no dispatch record; resume requires explicit reconciliation".into())),
 }
}
pub fn spawn_durable_restored_pinned<F>(
 runtime:&Runtime,pin:ImagePin,actor:ActorKey,inbox:Arc<DurableInbox>,
 plan:Arc<ContinuationPlan>,saved_frame:&[u8],
 mailbox_capacity:usize,budget:u32,effect:F,
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{
  return Err(HostError::InvalidPinReason);
 }
 let code=Arc::clone(pin.code());
 let context=DurableExecution{inbox,actor,release_id:code.release_id};
 let (machine,outbox)=PlanMachine::restore(plan,saved_frame)
  .map_err(HostError::Plan)?;
 let Some(id)=machine.pending_request_id() else{
  return Err(HostError::Frame(ResumeError::WrongEvent));
 };
 let replay=recover_reply(&context,id,saved_frame)?;
 let session=spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
  mailbox_capacity,budget,StartMode::Waiting(id),Some(context),None,effect)?;
 if let Some(bytes)=replay{session.responder().reply(id,bytes)?;}
 Ok(session)
}
pub fn spawn_durable_native_restored_pinned<F>(
 runtime:&Runtime,pin:ImagePin,actor:ActorKey,inbox:Arc<DurableInbox>,
 handle:ActorHandle,type_id:u128,saved_frame:Vec<u8>,request_id:u64,
 mailbox_capacity:usize,budget:u32,effect:F,
)->Result<AsyncSession,HostError>
where F:Fn(AwaitRequest,ReplyPort)+Send+'static,
{
 if pin.reason()!=RetainReason::Continuation{
  return Err(HostError::InvalidPinReason);
 }
 if request_id==0||saved_frame.is_empty(){
  return Err(HostError::Frame(ResumeError::WrongEvent));
 }
 let code=Arc::clone(pin.code());
 let context=DurableExecution{inbox,actor,release_id:code.release_id};
 let replay=recover_reply(&context,request_id,&saved_frame)?;
 let (machine,outbox)=NativeMachine::new(Arc::clone(&code),handle,type_id,saved_frame)
  .map_err(HostError::Plan)?;
 let session=spawn_inner_mode(runtime,code,Some(pin),machine,outbox,
  mailbox_capacity,budget,StartMode::Waiting(request_id),Some(context),None,effect)?;
 if let Some(bytes)=replay{session.responder().reply(request_id,bytes)?;}
 Ok(session)
}
#[cfg(test)]
mod tests {
    use super::*;
    use cel_schema::{decode, encode};
    use celc_continuation::lower;
    use celc_parser::{parse, Item};

    #[test]
    fn runs_two_awaits_without_blocking_actor_worker() {
        let ast = parse("async work(n:i64):i64 -> answer:i64=await first(n), await second(answer), return answer .").unwrap();
        let Item::Function(f) = &ast.items[0] else { panic!() };
        let plan = Arc::new(lower(f).unwrap());
        let runtime = Runtime::new(2, 4).unwrap();
        let (tx, rx) = mpsc::sync_channel(4);
        let session = spawn(&runtime,
            Arc::new(CodeImage::new(1,[1u8;32],1,())),
            plan, 9, vec![Value::I64(7)], 16, 8,
            move |request, reply| { tx.send((request, reply)).unwrap(); },
        ).unwrap();
        let (first, responder) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.callee, "first");
        assert_eq!(first.arguments, vec![Value::I64(7)]);
        responder.reply(first.request_id, encode(&Value::I64(12)).unwrap()).unwrap();
        let (second, responder) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(second.callee, "second");
        responder.reply(second.request_id, encode(&Value::Null).unwrap()).unwrap();
        assert_eq!(decode(&session.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap(),
            Value::I64(12));
    }

    #[test]
    fn late_timer_registration_after_accepted_reply_does_not_consume_capacity(){
        let ast=parse("async work():i64 -> x:i64=await wait(), return x .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!()};
        let plan=Arc::new(lower(f).unwrap());
        let runtime=Runtime::new(1,8).unwrap();
        let timers=Arc::new(TimerService::start(1));
        let (tx,rx)=mpsc::sync_channel(1);
        let session=spawn(&runtime,Arc::new(CodeImage::new(81,[81u8;32],1,())),
            plan,25,vec![],8,8,move |request,port|{
                tx.send((request,port)).unwrap();
            }).unwrap();
        let (request,port)=rx.recv_timeout(Duration::from_secs(2)).unwrap();
        port.reply(request.request_id,encode(&Value::I64(11)).unwrap()).unwrap();
        port.schedule_tracked_timeout(&timers,request.request_id,
            Duration::from_secs(3600),Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(timers.pending(),0);
        assert_eq!(decode(&session.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap(),
                   Value::I64(11));
    }
    #[test]
    fn successful_reply_cancels_its_tracked_timeout_without_stale_timer_capacity(){
        let ast=parse("async work():i64 -> x:i64=await wait(), return x .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!()};
        let plan=Arc::new(lower(f).unwrap());
        let runtime=Runtime::new(1,8).unwrap();
        let timers=Arc::new(TimerService::start(2));
        let (tx,rx)=mpsc::sync_channel(1);
        let session=spawn(&runtime,Arc::new(CodeImage::new(71,[71u8;32],1,())),
            plan,19,vec![],8,8,move |request,port|{
                tx.send((request,port)).unwrap();
            }).unwrap();
        let (request,port)=rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let expired=Arc::new(AtomicBool::new(false));
        port.schedule_tracked_timeout(&timers,request.request_id,
            Duration::from_secs(3600),Arc::clone(&expired)).unwrap();
        assert_eq!(timers.pending(),1);
        port.reply(request.request_id,encode(&Value::I64(42)).unwrap()).unwrap();
        assert_eq!(timers.pending(),0);
        assert!(!expired.load(Ordering::Acquire));
        assert_eq!(decode(&session.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap(),
                   Value::I64(42));
    }
    #[test]
    fn parent_exit_event_cancels_await_and_detaches_subscription_at_terminal(){
        let ast=parse("async work():i64 -> x:i64=await never(), return x .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!()};
        let plan=Arc::new(lower(f).unwrap());
        let runtime=Runtime::new(2,8).unwrap();
        let parent=runtime.spawn(4,|_:(),_|ActorDecision::Continue).unwrap();
        let (tx,rx)=mpsc::sync_channel(1);
        let session=spawn(&runtime,Arc::new(CodeImage::new(72,[72u8;32],1,())),
            plan,20,vec![],8,8,move |request,_port|{
                tx.send(request).unwrap();
            }).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let subscription=parent.watch_exit_callback(
            session.responder().cancel_on_parent_exit()
        ).unwrap();
        session.retain_parent_exit_link(Box::new(subscription));
        assert!(parent.close());
        assert!(matches!(session.recv_timeout(Duration::from_secs(2)),
            Err(HostError::Step(_))));
        let controls=session.responder.controls.clone();
        assert!(controls.exit_links.lock().unwrap().is_empty());
    }
    #[test]
    fn late_parent_exit_watch_registration_after_fast_completion_is_immediately_detached(){
        let ast=parse("async work():i64 -> return 7 .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!()};
        let plan=Arc::new(lower(f).unwrap());
        let runtime=Runtime::new(1,4).unwrap();
        let parent=runtime.spawn(2,|_:(),_|ActorDecision::Continue).unwrap();
        let session=spawn(&runtime,Arc::new(CodeImage::new(77,[77u8;32],1,())),
            plan,24,vec![],8,8,|_,_|panic!("no await expected")).unwrap();
        assert_eq!(decode(&session.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap(),
                   Value::I64(7));
        let subscribed=parent.watch_exit_callback(
            session.responder().cancel_on_parent_exit()
        ).unwrap();
        session.retain_parent_exit_link(Box::new(subscribed));
        assert!(session.responder.controls.terminal.load(Ordering::Acquire));
        assert!(session.responder.controls.exit_links.lock().unwrap().is_empty());
        assert!(parent.close());
    }
    #[test]
    fn force_closed_private_continuation_cleans_up_timer_and_parent_subscription(){
        let ast=parse("async work():i64 -> x:i64=await wait(), return x .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!()};
        let plan=Arc::new(lower(f).unwrap());
        let runtime=Runtime::new(2,8).unwrap();
        let timers=Arc::new(TimerService::start(2));
        let parent=runtime.spawn(2,|_:(),_|ActorDecision::Continue).unwrap();
        let (tx,rx)=mpsc::sync_channel(1);
        let session=spawn(&runtime,Arc::new(CodeImage::new(75,[75u8;32],1,())),
            plan,22,vec![],8,8,move |request,port|{
                tx.send((request,port)).unwrap();
            }).unwrap();
        let (request,port)=rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let subscribed=parent.watch_exit_callback(
            session.responder().cancel_on_parent_exit()
        ).unwrap();
        session.retain_parent_exit_link(Box::new(subscribed));
        port.schedule_tracked_timeout(&timers,request.request_id,
            Duration::from_secs(3600),Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(timers.pending(),1);
        assert!(session.responder.address.close());
        assert_eq!(timers.pending(),0);
        assert!(session.responder.controls.exit_links.lock().unwrap().is_empty());
        assert!(parent.close());
    }
    #[test]
    fn parent_already_exited_fires_immediate_cancellation_hook(){
        let ast=parse("async work():i64 -> x:i64=await wait(), return x .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!()};
        let plan=Arc::new(lower(f).unwrap());
        let runtime=Runtime::new(2,8).unwrap();
        let parent=runtime.spawn(2,|_:(),_|ActorDecision::Continue).unwrap();
        assert!(parent.close());
        let (tx,rx)=mpsc::sync_channel(1);
        let session=spawn(&runtime,Arc::new(CodeImage::new(76,[76u8;32],1,())),
            plan,23,vec![],8,8,move |request,_port|{
                tx.send(request).unwrap();
            }).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let link=parent.watch_exit_callback(
            session.responder().cancel_on_parent_exit()
        ).unwrap();
        session.retain_parent_exit_link(Box::new(link));
        assert!(matches!(session.recv_timeout(Duration::from_secs(2)),
            Err(HostError::Step(_))));
    }
    #[test]
    fn suspended_frames_keep_typed_native_code_guard(){
        use cel_lifecycle::{ResidencyRegistry,RetainReason};
        let registry = ResidencyRegistry::new();
        let id = [3u8;32];
        registry.register(Arc::new(CodeImage::new(3,id,1,()))).unwrap();
        let ast = parse("async work():i64 -> n:i64=await wait(), return n .").unwrap();
        let Item::Function(f) = &ast.items[0] else { panic!() };
        let plan = Arc::new(lower(f).unwrap());
        let runtime = Runtime::new(1, 3).unwrap();
        let (tx,rx) = mpsc::sync_channel(1);
        let session = spawn_pinned(&runtime,
            registry.pin(id,RetainReason::Continuation).unwrap(),
            plan,7,vec![],16,8,
            move |request, _port| { tx.send(request).unwrap(); },
        ).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(registry.pins(id),Ok(1));
        assert!(!registry.reclaim(id));
        session.cancel().unwrap();
        assert!(matches!(session.recv_timeout(Duration::from_secs(2)),
            Err(HostError::Step(_))));
        assert_eq!(registry.pins(id),Ok(0));
        assert!(registry.reclaim(id));
    }
    #[test]
    fn restored_waiting_source_does_not_reemit_effect(){
        use cel_lifecycle::{ResidencyRegistry,RetainReason};
        use cel_coro::{Budget,Continuation};
        let ast=parse("async work(n:i64):i64 -> x:i64=await once(n), return x .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!();};
        let plan=Arc::new(lower(f).unwrap());
        let (mut original,_outbox)=PlanMachine::new(plan.clone(),4,vec![Value::I64(3)]).unwrap();
        let wanted=(4u64<<32)|1;
        assert_eq!(original.resume(Event::Start,&mut Budget::new(8)),
            Step::Waiting{request_id:wanted});
        let persisted=original.snapshot().unwrap();
        let registry=ResidencyRegistry::new();
        let id=[8u8;32];
        registry.register(Arc::new(CodeImage::new(8,id,1,()))).unwrap();
        let runtime=Runtime::new(2,8).unwrap();
        let calls=Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count=Arc::clone(&calls);
        let session=spawn_restored_pinned(&runtime,
            registry.pin(id,RetainReason::Continuation).unwrap(),
            plan,&persisted,16,8,
            move |_req,_port|{count.fetch_add(1,std::sync::atomic::Ordering::SeqCst);},
        ).unwrap();
        let bytes=encode(&Value::I64(14)).unwrap();
        session.responder().reply(wanted,bytes.clone()).unwrap();
        assert_eq!(session.recv_timeout(Duration::from_secs(2)).unwrap(),bytes);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst),0);
        assert_eq!(registry.pins(id),Ok(0));
    }
    #[test]
    fn durable_effect_syncs_intent_and_committed_reply(){
        use cel_lifecycle::{ResidencyRegistry,RetainReason};
        use std::time::{SystemTime,UNIX_EPOCH};
        let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path=std::env::temp_dir().join(format!("cel-host-inbox-{nonce}"));
        let inbox=Arc::new(DurableInbox::open(&path).unwrap());
        let registry=ResidencyRegistry::new();
        let release=[4u8;32];
        registry.register(Arc::new(CodeImage::new(1,release,1,()))).unwrap();
        let ast=parse("async work(n:i64):i64 -> a:i64=await double(n), return a .").unwrap();
        let Item::Function(f)=&ast.items[0] else{panic!()};
        let plan=Arc::new(lower(f).unwrap());
        let actor=ActorKey{durable_id:100,incarnation:1};
        let runtime=Runtime::new(2,8).unwrap();
        let session=spawn_durable_pinned(&runtime,
            registry.pin(release,RetainReason::Continuation).unwrap(),
            actor,inbox.clone(),plan,4,vec![Value::I64(5)],16,8,
            move |request,port|{
                let reply=encode(&Value::I64(10)).unwrap();
                port.reply(request.request_id,reply).unwrap();
            },
        ).unwrap();
        assert_eq!(decode(&session.recv_timeout(Duration::from_secs(2)).unwrap()),
            Ok(Value::I64(10)));
        let key=RequestKey{actor,request_id:((4u128)<<32)|1};
        let entry=inbox.find(key).unwrap();
        assert_eq!(entry.phase,Phase::Committed);
        assert!(entry.response.is_some());
        drop(session);
        drop(inbox);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn cancelled_actor_does_not_unload_old_code_before_offloaded_effect_finishes(){
        use cel_effects_executor::EffectExecutor;
        use cel_lifecycle::{ResidencyRegistry,RetainReason};
        let registry=ResidencyRegistry::new();
        let release=[91u8;32];
        registry.register(Arc::new(CodeImage::new(91,release,1,()))).unwrap();
        let ast=parse("async work():i64 -> n:i64=await external(), return n .").unwrap();
        let Item::Function(function)=&ast.items[0] else{panic!();};
        let plan=Arc::new(lower(function).unwrap());
        let runtime=Runtime::new(2,8).unwrap();
        let mut executor=EffectExecutor::new(1,2).unwrap();
        let (started_tx,started_rx)=mpsc::sync_channel::<()>(1);
        let (finish_tx,finish_rx)=mpsc::sync_channel::<()>(0);
        let session=spawn_pinned_offloaded(&runtime,
            registry.pin(release,RetainReason::Continuation).unwrap(),
            plan,1,vec![],16,8,executor.handle(),
            move |_request,_port|{
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
            },
        ).unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(registry.pins(release),Ok(2));
        session.cancel().unwrap();
        assert!(matches!(session.recv_timeout(Duration::from_secs(2)),
            Err(HostError::Step(_))));
        // The Actor has stopped, but the background callback is active.
        assert_eq!(registry.pins(release),Ok(1));
        assert!(!registry.reclaim(release));
        finish_tx.send(()).unwrap();
        executor.shutdown();
        assert_eq!(registry.pins(release),Ok(0));
        assert!(registry.reclaim(release));
    }
    #[test]
    fn effect_pool_closed_yields_terminal_error_instead_of_actor_blocking(){
        use cel_effects_executor::EffectExecutor;
        use cel_lifecycle::{ResidencyRegistry,RetainReason};
        let registry=ResidencyRegistry::new();
        let release=[92u8;32];
        registry.register(Arc::new(CodeImage::new(92,release,1,()))).unwrap();
        let mut executor=EffectExecutor::new(1,1).unwrap();
        let handle=executor.handle();
        executor.shutdown();
        let ast=parse("async work():i64 -> n:i64=await external(), return n .").unwrap();
        let Item::Function(function)=&ast.items[0] else{panic!();};
        let runtime=Runtime::new(2,8).unwrap();
        let session=spawn_pinned_offloaded(&runtime,
            registry.pin(release,RetainReason::Continuation).unwrap(),
            Arc::new(lower(function).unwrap()),1,vec![],16,8,handle,
            move |_request,_port|{},
        ).unwrap();
        assert_eq!(session.recv_timeout(Duration::from_secs(2)),
            Err(HostError::EffectPoolClosed));
        assert!(registry.reclaim(release));
    }
    #[test]
    fn cancellation_is_terminal() {
        let ast = parse("async work():i64 -> n:i64=await wait(), return n .").unwrap();
        let Item::Function(f) = &ast.items[0] else { panic!() };
        let plan = Arc::new(lower(f).unwrap());
        let runtime = Runtime::new(1, 2).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        let session = spawn(&runtime,
            Arc::new(CodeImage::new(1,[1u8;32],1,())),
            plan, 5, vec![], 16, 8,
            move |request, _| { tx.send(request).unwrap(); },
        ).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        session.cancel().unwrap();
        assert!(matches!(session.recv_timeout(Duration::from_secs(2)),
            Err(HostError::Step(_))));
    }

    #[test]
    fn offloaded_panic_payload_drops_while_old_code_is_still_pinned(){
        use cel_effects_executor::EffectExecutor;
        use cel_lifecycle::{ResidencyRegistry,RetainReason};
        use std::sync::atomic::{AtomicBool,Ordering};
        struct NativePayload{
            registry:Arc<ResidencyRegistry>,
            release:[u8;32],
            observed:Arc<AtomicBool>,
        }
        impl Drop for NativePayload{
            fn drop(&mut self){
                // This destructor could invoke guest native drop glue.
                assert!(self.registry.pins(self.release).unwrap()>0,
                    "panic payload Drop must precede last CodeImage pin");
                self.observed.store(true,Ordering::Release);
            }
        }
        let registry=Arc::new(ResidencyRegistry::new());
        let release=[93u8;32];
        registry.register(Arc::new(CodeImage::new(93,release,1,()))).unwrap();
        let ast=parse("async work():i64 -> n:i64=await external(), return n .").unwrap();
        let Item::Function(function)=&ast.items[0] else{panic!();};
        let plan=Arc::new(lower(function).unwrap());
        let runtime=Runtime::new(2,8).unwrap();
        let mut executor=EffectExecutor::new(1,2).unwrap();
        let inspected=Arc::new(AtomicBool::new(false));
        let reg=Arc::clone(&registry);
        let observed=Arc::clone(&inspected);
        let session=spawn_pinned_offloaded(&runtime,
            registry.pin(release,RetainReason::Continuation).unwrap(),
            plan,1,vec![],16,8,executor.handle(),
            move |_request,_port|{
                std::panic::panic_any(NativePayload{
                    registry:Arc::clone(&reg),release,observed:Arc::clone(&observed)
                });
            },
        ).unwrap();
        assert!(matches!(session.recv_timeout(Duration::from_secs(2)),
            Err(HostError::Step(_))));
        executor.shutdown();
        assert!(inspected.load(Ordering::Acquire));
        assert_eq!(registry.pins(release),Ok(0));
        assert!(registry.reclaim(release));
    }

    #[test]
    fn actor_async_host_selects_signed_multi_method_directory_before_native_machine(){
        use cel_schema::{Field,Kind};
        use cel_lifecycle::ResidencyRegistry;
        let residency=ResidencyRegistry::new();
        let id=[249u8;32];
        residency.register(Arc::new(CodeImage::new(249,id,2,()))).unwrap();
        let schema=Schema{type_id:981,version:2,fields:vec![
            Field{id:1,name:"balance".into(),kind:Kind::U64,
                default:Some(Value::U64(20))}
        ]};
        let descriptor=|id,name:&str|AsyncActorSnapshotContract{
            actor_type_id:981,schema_version:2,message_id:id,
            qualified_handler:format!("Wallet.{name}"),
            state_fields:vec![(1,Kind::U64)],argument_types:vec![Kind::Bool],
        };
        let directory=AsyncActorDirectory{handlers:vec![
            descriptor(7,"Quote"),descriptor(8,"Audit")
        ]};
        let signed=directory.encode(&schema).unwrap();
        let state=Value::Record(BTreeMap::new());
        let message=Value::Record(BTreeMap::from([
            (0,Value::U64(8)),(1,Value::Bool(true))
        ]));
        let frame=directory.make_start_frame(&schema,11,&state,&message).unwrap();
        let Value::Record(parsed)=cel_schema::decode(&frame).unwrap() else{
            panic!("hybrid start must be Record");
        };
        assert_eq!(parsed.get(&3),Some(&Value::U64(8)));
        let runtime=Runtime::new(1,4).unwrap();
        let handle=ActorHandle{slot:3,generation:9};
        // CodeImage intentionally lacks native DLL. The VALID hybrid
        // contract must reach NativeMachine and fail there, not on
        // directory decoding or handler selection.
        let err=spawn_native_actor_snapshot_pinned(
            &runtime,residency.pin(id,RetainReason::Continuation).unwrap(),
            handle,&signed,&schema,11,&state,&message,4,8,|_,_|{}
        );
        assert!(matches!(err,Err(HostError::Plan(_))));
        let invalid=Value::Record(BTreeMap::from([
            (0,Value::U64(99)),(1,Value::Bool(true))
        ]));
        let err=spawn_native_actor_snapshot_pinned(
            &runtime,residency.pin(id,RetainReason::Continuation).unwrap(),
            handle,&signed,&schema,11,&state,&invalid,4,8,|_,_|{}
        );
        assert!(matches!(err,Err(HostError::Plan(_))));
        assert_eq!(residency.pins(id),Ok(0));
        assert!(residency.reclaim(id));
    }
    #[test]
    fn actor_async_snapshot_host_rejects_wrong_version_handler_and_type_before_native_ffi(){
        use cel_schema::{Field,Kind};
        use cel_lifecycle::ResidencyRegistry;
        let registry=ResidencyRegistry::new();
        let id=[244u8;32];
        registry.register(Arc::new(CodeImage::new(244,id,2,()))).unwrap();
        let schema=Schema{type_id:917,version:2,fields:vec![
            Field{id:1,name:"gold".into(),kind:Kind::U64,
                default:Some(Value::U64(10))}
        ]};
        let contract=AsyncActorSnapshotContract{
            actor_type_id:917,schema_version:2,message_id:4,
            qualified_handler:"Bank.Fetch".into(),
            state_fields:vec![(1,Kind::U64)],
            argument_types:vec![Kind::Bool],
        };
        let contract_bytes=contract.encode().unwrap();
        let state=Value::Record(BTreeMap::new());
        let valid=Value::Record(BTreeMap::from([
            (0,Value::U64(4)),(1,Value::Bool(true))
        ]));
        let wrong_id=Value::Record(BTreeMap::from([
            (0,Value::U64(5)),(1,Value::Bool(true))
        ]));
        let runtime=Runtime::new(1,4).unwrap();
        let actor=ActorHandle{slot:1,generation:1};
        let admit=|raw:&[u8],schema:&Schema,message:&Value|{
            spawn_native_actor_snapshot_pinned(
                &runtime,registry.pin(id,RetainReason::Continuation).unwrap(),
                actor,raw,schema,1,&state,message,4,8,|_,_|{}
            )
        };
        assert!(matches!(admit(b"corrupt",&schema,&valid),Err(HostError::Plan(_))));
        assert!(matches!(admit(&contract_bytes,&schema,&wrong_id),Err(HostError::Plan(_))));
        let mismatched=Schema{version:1,..schema.clone()};
        assert!(matches!(admit(&contract_bytes,&mismatched,&valid),Err(HostError::Plan(_))));
        // Correct schema/message reaches trusted native loader, but
        // this test CodeImage contains NO NativeCode library. It must
        // reject there without starting an unpinned Actor continuation.
        assert!(matches!(admit(&contract_bytes,&schema,&valid),Err(HostError::Plan(_))));
        assert_eq!(registry.pins(id),Ok(0));
        assert!(registry.reclaim(id));
    }
}
