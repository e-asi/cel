//! Experimental cel S0 Runtime: bounded Actor mailboxes and cooperative scheduling.
//! Experimental only: no native hot loading, continuation migration or preemption.
//!
//! Invariant: send and scheduled-token publication share the mailbox lock;
//! the stealing scheduler never holds a mailbox lock. The token prevents
//! double dispatch and lost wakeups. Capacity counts queued, not in-flight.

use std::collections::{HashMap,HashSet,VecDeque};
use std::fmt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc,Weak,Mutex,MutexGuard, mpsc::{SyncSender,TrySendError}};
use cel_scheduler::{Runnable, Scheduler, SchedulerHandle};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One failed message or panic-payload destructor must not strand the
/// Actor's running/draining bookkeeping. Cleanup never holds mailbox or
/// handler locks. Native process abort/UB remains outside this boundary.
fn discard_untrusted<T>(value:T){
    if let Err(payload)=catch_unwind(AssertUnwindSafe(||drop(value))){
        // A panic payload can itself have a panicking Drop.
        // The second catch prevents it from escaping cleanup as well.
        let _=catch_unwind(AssertUnwindSafe(||drop(payload)));
    }
}
fn discard_messages<M>(mut messages:VecDeque<M>){
    // Dropping a VecDeque as one value aborts its cleanup at the first
    // panicking item. Drain one-by-one so every queued native image pin
    // and user message receives its own cleanup attempt.
    while let Some(message)=messages.pop_front(){
        discard_untrusted(message);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActorId {
    pub slot: u64,
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActorDecision {
    Continue,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    HandlerStopped,
    Panicked,
    ExplicitClose,
}

/// Notification issued only after a closed Actor has NO executing handler.
/// An OS thread panic/abort or unsafe native callback is not recoverable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActorExit {
    pub id: ActorId,
    pub reason: StopReason,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorError { Capacity }
pub const MAX_ACTOR_EXTERNAL_WORK:usize=65536;


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActorContext {
    pub id: ActorId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActorStatus {
    pub pending: usize,
    pub scheduled: bool,
    pub closed: bool,
    pub drain_requested: bool,
    /// Admission is frozen for a drain or a Handler boundary.
    pub pause_requested: bool,
    /// No scheduled or in-flight Actor turn remains; handler is alive.
    pub paused: bool,
    /// Registered external native/async operations that still pin
    /// this Actor's current code generation.
    pub external_work:usize,
    pub processed: u64,
    pub stop_reason: Option<StopReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeError {
    InvalidWorkerCount,
    InvalidBudget,
    InvalidMailboxCapacity,
    ActorIdExhausted,
    ActorSystemAlreadyAttached,
    Shutdown,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SendError<M> {
    Full(M),
    Closed(M),
    RuntimeStopped(M),
}

/// All-or-nothing admission failure. The ORIGINAL owned batch is
/// returned without cloning or dropping any payload under mailbox locks.
#[derive(Debug, PartialEq, Eq)]
pub enum SendBatchError<M> {
    Full(Vec<M>),
    Closed(Vec<M>),
    RuntimeStopped(Vec<M>),
}
impl<M> SendBatchError<M>{
    pub fn into_messages(self)->Vec<M>{
        match self{
            Self::Full(messages)|Self::Closed(messages)|
            Self::RuntimeStopped(messages)=>messages,
        }
    }
}
impl<M> fmt::Display for SendBatchError<M>{
    fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{
        match self{
            Self::Full(_)=>write!(f,"actor mailbox lacks capacity for entire batch"),
            Self::Closed(_)=>write!(f,"actor is closed"),
            Self::RuntimeStopped(_)=>write!(f,"runtime has stopped"),
        }
    }
}
impl<M: fmt::Debug> fmt::Display for SendError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full(_) => write!(f, "actor mailbox is full"),
            Self::Closed(_) => write!(f, "actor is closed"),
            Self::RuntimeStopped(_) => write!(f, "runtime has stopped"),
        }
    }
}

struct MailboxState<M> {
    messages: VecDeque<M>,
    scheduled: bool,
    closed: bool,
    processed: u64,
    stop_reason: Option<StopReason>,
    // Set together with dequeue, cleared together with handler outcome.
    running: bool,
    /// Stop new ingress but allow queued messages to finish.
    drain_requested: bool,
    pause_requested: bool,
    freeze_queued: bool,
    paused: bool,
    /// Safepoints and exit publication wait until every external
    /// async/FFI lease finishes or is cancelled and finalized.
    external_work:usize,
    pause_epoch:u64,
    exit_published: bool,
    // Exit must await all native destructor/drop paths, not only handler.
    draining: usize,
    watchers: Vec<SyncSender<ActorExit>>,
    exit_callbacks: HashMap<u64,Box<dyn FnOnce(ActorExit)+Send+'static>>,
    next_exit_callback:u64,
}

/// Drain observers under the mailbox lock; deliver outside of it.
type ExitNotice=(ActorExit,Vec<SyncSender<ActorExit>>,
 Vec<Box<dyn FnOnce(ActorExit)+Send+'static>>);
fn take_exit_watchers<M>(
    state: &mut MailboxState<M>, id: ActorId
) -> Option<ExitNotice> {
    if !state.closed || state.running || state.draining!=0 ||
       state.external_work!=0 || state.exit_published { return None; }
    let reason = state.stop_reason?;
    state.exit_published = true;
    Some((ActorExit { id, reason }, std::mem::take(&mut state.watchers),
     std::mem::take(&mut state.exit_callbacks).into_values().collect()))
}
fn publish_exit(notices: Option<ExitNotice>) {
    if let Some((event, watchers, callbacks)) = notices {
        // Coalesced bounded channels can be full: the supervisor also
        // inspects durable child status after every wakeup.
        for watcher in watchers {
            match watcher.try_send(event) {
                Ok(()) | Err(TrySendError::Full(_)) |
                Err(TrySendError::Disconnected(_)) => {},
            }
        }
        // Only lightweight, nonblocking control callbacks belong here.
        // They run AFTER mailbox locks and handler state are released.
        for callback in callbacks {
            let outcome=catch_unwind(AssertUnwindSafe(||callback(event)));
            if let Err(payload)=outcome {discard_untrusted(payload);}
        }
    }
}

struct Mailbox<M> {
    state: Mutex<MailboxState<M>>,
    closed_fast: std::sync::atomic::AtomicBool,
    capacity: usize,
}
/// A concurrent close and terminating handler may drain independently.
/// Only the final completed drain may issue a one-shot terminal notice.
fn finish_drain<M>(mailbox:&Mailbox<M>,id:ActorId) {
    let notices={
        let mut state=lock(&mailbox.state);
        debug_assert!(state.draining>0);
        state.draining-=1;
        take_exit_watchers(&mut state,id)
    };
    publish_exit(notices);
}

/// A single close path shared by ActorRef::close and Runtime::shutdown.
/// Do not destroy queued messages, native owned buffers, or exit callback
/// captures while holding the Actor mailbox mutex.
fn close_mailbox<M>(mailbox:&Mailbox<M>,id:ActorId)->bool{
    let (changed,abandoned)={
        let mut state=lock(&mailbox.state);
        if state.closed{
            (false,VecDeque::new())
        }else{
            mailbox.closed_fast.store(true,Ordering::Release);
            state.closed=true;
            state.scheduled=false;
            state.stop_reason=Some(StopReason::ExplicitClose);
            state.draining+=1;
            (true,std::mem::take(&mut state.messages))
        }
    };
    discard_messages(abandoned);
    if changed { finish_drain(mailbox,id); }
    changed
}

/// Finalization of an Actor shutdown is deliberately deferred until
/// EVERY registered Actor has been marked closed. A finalizer may run
/// arbitrary message destructors and user exit callbacks.
type ShutdownFinish=Box<dyn FnOnce()+Send+'static>;
/// Heterogeneous, weak shutdown handles: the Runtime must not own strong
/// Actor references or keep otherwise-unused native handler images alive.
trait ShutdownActor:Send+Sync{
    fn begin_shutdown(&self)->Option<ShutdownFinish>;
}
fn begin_shutdown_mailbox<M:Send+'static>(
    mailbox:Arc<Mailbox<M>>,id:ActorId,
)->Option<ShutdownFinish>{
    let abandoned={
        let mut state=lock(&mailbox.state);
        if state.closed{return None;}
        mailbox.closed_fast.store(true,Ordering::Release);
        state.closed=true;
        state.scheduled=false;
        state.stop_reason=Some(StopReason::ExplicitClose);
        state.draining+=1;
        std::mem::take(&mut state.messages)
    };
    Some(Box::new(move||{
        // User queue destructors and notification callbacks cannot run
        // under mailbox lock or before sibling Actors are marked closed.
        discard_messages(abandoned);
        finish_drain(&mailbox,id);
    }))
}

/// Unsubscribes an Actor exit callback on Drop, preventing a live
/// parent from accumulating callbacks for already-finished children.
/// Removal and callback dispatch are exclusive under the mailbox
/// lock; an exit callback already claimed by dispatch may still run.
pub struct ActorExitWatch<M:Send+'static>{
    mailbox:Weak<Mailbox<M>>,
    id:u64,
}
impl<M:Send+'static> Drop for ActorExitWatch<M>{
 fn drop(&mut self){
  if let Some(mailbox)=self.mailbox.upgrade(){
   let callback={lock(&mailbox.state).exit_callbacks.remove(&self.id)};
   drop(callback); // never drop user captures under mailbox mutex
  }
 }
}

struct ActorTask<M, F> {
    mailbox: Arc<Mailbox<M>>,
    handler: Mutex<F>,
    id: ActorId,
}
impl<M,F> ShutdownActor for ActorTask<M,F>
where
    M:Send+'static,
    F:FnMut(M,&ActorContext)->ActorDecision+Send+'static,
{
    fn begin_shutdown(&self)->Option<ShutdownFinish>{
        begin_shutdown_mailbox(Arc::clone(&self.mailbox),self.id)
    }
}

/// Finalize a cooperative budget slice under the same mailbox lock
/// used by pause admission, so no pause can be stranded between
/// checking the queue and releasing the scheduling token.
fn settle_actor_slice<M>(mailbox:&Mailbox<M>)->bool{
    let mut state=lock(&mailbox.state);
    if state.messages.is_empty() || state.closed || state.paused || state.freeze_queued{
        state.scheduled=false;
        if state.pause_requested && !state.closed &&
           !state.running && (state.messages.is_empty() || state.freeze_queued){
            state.paused=true;
        }
        false
    }else{
        true
    }
}
impl<M, F> Runnable for ActorTask<M, F>
where
    M: Send + 'static,
    F: FnMut(M, &ActorContext) -> ActorDecision + Send + 'static,
{
    fn run(&self, budget: usize) -> bool {
        for _ in 0..budget {
            let message = {
                let mut state = lock(&self.mailbox.state);
                if state.closed || state.paused {
                    state.scheduled = false;
                    return false;
                }
                if state.freeze_queued {
                    state.paused=true;
                    state.scheduled=false;
                    return false;
                }
                match state.messages.pop_front() {
                    Some(message) => {
                        state.running = true;
                        message
                    },
                    None => {
                        state.scheduled = false;
                        if state.pause_requested {state.paused=true;}
                        return false;
                    }
                }
            };

            // Unwinding is caught before releasing the handler mutex.
            // Native faults and aborting panics are NOT isolated.
            let result = {
                let mut handler = lock(&self.handler);
                catch_unwind(AssertUnwindSafe(|| (*handler)(message, &ActorContext { id: self.id })))
            };
            // A panic payload can have a user-defined Drop which queries
            // Actor status, reenters a loader or releases native CodeImage
            // pins. Destroy it OUTSIDE the mailbox and handler locks.
            let outcome=result.map_err(|payload|{
                discard_untrusted(payload);
            });
            // Atomically clear 'running' and record the termination reason.
            // The later drain barrier fences queued-message destructors.
            let (closed, paused, abandoned) = {
                let mut state = lock(&self.mailbox.state);
                state.running = false;
                match outcome {
                    Ok(decision) => {
                        state.processed = state.processed.saturating_add(1);
                        if decision == ActorDecision::Stop && !state.closed {
                            self.mailbox.closed_fast.store(true, Ordering::Release);
                            state.closed = true;
                            state.stop_reason = Some(StopReason::HandlerStopped);
                        }
                    }
                    Err(_) => {
                        if !state.closed {
                            self.mailbox.closed_fast.store(true, Ordering::Release);
                            state.closed = true;
                            state.stop_reason = Some(StopReason::Panicked);
                        }
                    }
                }
                if state.drain_requested&&!state.closed&&state.messages.is_empty(){
                    self.mailbox.closed_fast.store(true,Ordering::Release);
                    state.closed=true;
                    state.stop_reason=Some(StopReason::ExplicitClose);
                }
                if state.pause_requested&&!state.closed&&(state.messages.is_empty()||state.freeze_queued){
                    state.paused=true;
                    state.scheduled=false;
                }
                let abandoned = if state.closed {
                    state.scheduled = false;
                    state.draining+=1;
                    std::mem::take(&mut state.messages)
                } else { VecDeque::new() };
                (state.closed,state.paused,abandoned)
            };
            // Native destructors and watcher delivery never run inside
            // the mailbox or handler mutex. A concurrent close() may
            // still be dropping its own abandoned messages.
            discard_messages(abandoned);
            if closed {
                finish_drain(&self.mailbox,self.id);
                return false;
            }
            // Once the final admitted message finishes, the Actor is
            // quiescent but NOT exited. No ready token is republished.
            if paused{return false;}
        }
        settle_actor_slice(&self.mailbox)
    }
}

/// Primary Actor runtime with M:N work-stealing scheduling.
/// Actor mailbox admission is serialized by its own mutex; each Actor holds
/// only one scheduling token while queued/running, preventing parallel handlers.
/// Public entry point for the cel virtual machine.
/// `Runtime` remains an alias-compatible implementation name for existing
/// integrations; new applications should prefer `Vm`.
pub type Vm = Runtime;
pub type VmError = RuntimeError;

struct ActorRegistry {
    entries: Vec<Weak<dyn ShutdownActor>>,
    next_compact_at: usize,
}

pub struct Runtime {
    instance_id: u64,
    actor_system_attached: std::sync::atomic::AtomicBool,
    scheduler: Scheduler,
    // Actor registration and VM shutdown are fenced by the actors mutex.
    // This flag is written under that mutex and checked again at insertion.
    shutdown_requested: std::sync::atomic::AtomicBool,
    next_slot: AtomicU64,
    // Registry is weak and grows with live Actors. Compact stale entries
    // at a doubling watermark so live counts near a power of two never
    // trigger O(N^2) repeated scans.
    actors: Mutex<ActorRegistry>,
    shutdown_hooks: Mutex<Vec<Box<dyn FnOnce()+Send+'static>>>,

}

/// Typed process-local address; generation never reused in this initial runtime.
/// An exclusive pause capability for one Actor admission epoch.
/// It is intentionally NOT Clone. A dropped token does NOT reopen
/// message ingress: a failed/aborted release stays frozen (fail closed)
/// until its coordinator explicitly calls resume().
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum PauseError{Closed,AlreadyPending,RuntimeStopped,EpochExhausted}
pub struct ActorPause<M:Send+'static>{
    mailbox:Arc<Mailbox<M>>,
    scheduler:SchedulerHandle,
    runner:Arc<dyn Runnable>,
    id:ActorId,
    epoch:u64,
}
impl<M:Send+'static> ActorPause<M>{
    pub fn actor_id(&self)->ActorId{self.id}
    /// A numerical ActorId is only scoped to one Runtime. Verify the
    /// actual mailbox Arc identity before using this pause token to
    /// rebind a native handler or migrate an Actor's state.
    pub fn belongs_to(&self,actor:&ActorRef<M>)->bool{
        self.id==actor.id()&&Arc::ptr_eq(&self.mailbox,&actor.mailbox)
    }
    pub fn same_target(&self,other:&Self)->bool{
        Arc::ptr_eq(&self.mailbox,&other.mailbox)
    }
    pub fn target_identity(&self)->usize{
        Arc::as_ptr(&self.mailbox) as usize
    }
    pub fn is_quiescent(&self)->bool{
        self.is_quiescent_with_queued_work(0)
    }
    /// A cooperating driver can account for the leases attached to its
    /// own frozen queue. Those leases keep their messages alive.
    pub fn is_quiescent_with_queued_work(&self,queued:usize)->bool{
        let state=lock(&self.mailbox.state);
        state.pause_epoch==self.epoch&&state.paused&&
        state.external_work==queued&&(queued==0||state.freeze_queued)&&!state.closed&&
        !(state.drain_requested&&state.freeze_queued)&&
        !state.running&&!state.scheduled
    }
    /// Explicitly reopen admission after all code/state/ABI checks
    /// have succeeded, or cancel a pending pause before cutover.
    /// An older token cannot reopen a later epoch or a closed Actor.
    pub fn resume(self)->bool{
        if self.scheduler.is_stopped(){return false;}
        let mut state=lock(&self.mailbox.state);
        if state.closed||(state.drain_requested&&!state.freeze_queued)||
           !state.pause_requested||state.pause_epoch!=self.epoch{
            return false;
        }
        if !state.scheduled&&!state.messages.is_empty(){
            if !self.scheduler.enqueue(Arc::clone(&self.runner)){return false;}
            state.scheduled=true;
        }
        state.pause_requested=false;
        state.paused=false;
        state.freeze_queued=false;
        true
    }
}
/// An external Actor work lease is acquired while admission is
/// still open and MUST remain live through all old-code callback,
/// cancellation, native teardown and message/FFI buffer destruction.
///
/// Dropping the final lease may publish a delayed Actor exit. All
/// notification callbacks run AFTER releasing the mailbox mutex.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum ExternalWorkError{Closed,Full,RuntimeStopped}
#[must_use="hold the lease through native callback completion and teardown"]
pub struct ActorWorkGuard<M:Send+'static>{
    mailbox:Arc<Mailbox<M>>,
    id:ActorId,
}
impl<M:Send+'static> ActorWorkGuard<M>{
    pub fn actor_id(&self)->ActorId{self.id}
    pub fn complete(self){drop(self);}
}
impl<M:Send+'static> Drop for ActorWorkGuard<M>{
    fn drop(&mut self){
        let notices={
            let mut state=lock(&self.mailbox.state);
            debug_assert!(state.external_work>0);
            state.external_work=state.external_work.saturating_sub(1);
            take_exit_watchers(&mut state,self.id)
        };
        publish_exit(notices);
    }
}
/// Safely acquire a homogeneous group of exclusive Actor safepoints.
/// Acquiring an incomplete group never leaves successfully-acquired
/// members frozen: their pause requests are explicitly canceled.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum PauseBatchError{
    DuplicateActor,
    Pause(PauseError),
    NotQuiescent,
    ResumeInterrupted{completed:usize},
}
pub struct ActorPauseBatch<M:Send+'static>{
    pauses:Vec<ActorPause<M>>,
}
impl<M:Send+'static> ActorPauseBatch<M>{
    /// Preflight duplicate Actor IDs BEFORE pausing anybody, and
    /// unwind the already acquired tokens if admission later fails.
    /// Every Actor in a batch must share the same message type M.
    pub fn acquire(actors:&[&ActorRef<M>])->Result<Self,PauseBatchError>{
        Self::acquire_mode(actors,false)
    }
    pub fn acquire_at_boundaries(actors:&[&ActorRef<M>])->Result<Self,PauseBatchError>{
        Self::acquire_mode(actors,true)
    }
    fn acquire_mode(actors:&[&ActorRef<M>],freeze_queued:bool)->Result<Self,PauseBatchError>{
        let mut seen=HashSet::with_capacity(actors.len());
        // ActorId slot/generation can repeat in an independent
        // Runtime; only the concrete mailbox identity is process
        // unique while these ActorRefs remain alive.
        if actors.iter().any(|actor|!seen.insert(
            Arc::as_ptr(&actor.mailbox) as usize
        )){
            return Err(PauseBatchError::DuplicateActor);
        }
        let mut pauses=Vec::with_capacity(actors.len());
        for actor in actors{
            match actor.request_pause(freeze_queued){
                Ok(token)=>pauses.push(token),
                Err(error)=>{
                    // Abort this INCOMPLETE admission transaction.
                    // If one previously paused Actor closed during
                    // cleanup, report the interrupted resume rather
                    // than falsely claiming every peer reopened.
                    let mut reopened=0;
                    let mut failed=false;
                    for token in pauses{
                        if token.resume(){reopened+=1;}
                        else{failed=true;}
                    }
                    return Err(if failed{
                        PauseBatchError::ResumeInterrupted{completed:reopened}
                    }else{
                        PauseBatchError::Pause(error)
                    });
                }
            }
        }
        Ok(Self{pauses})
    }
    pub fn len(&self)->usize{self.pauses.len()}
    pub fn is_empty(&self)->bool{self.pauses.is_empty()}
    /// Reborrow tokens for the VersionedCell batch migration gate.
    pub fn pauses(&self)->&[ActorPause<M>]{&self.pauses}
    pub fn all_quiescent(&self)->bool{
        self.pauses.iter().all(ActorPause::is_quiescent)
    }
    /// On a not-yet-drained Actor, return ownership of the whole batch
    /// so the management loop can retry after another handler turn.
    ///
    /// A concurrent terminal close between preflight and release can
    /// still cause a partial resume. Report the completed count and
    /// retain any unconsumed tokens; no false all-Actor guarantee.
    pub fn resume_all(self)
     ->Result<usize,(PauseBatchError,Self)>{
        if !self.all_quiescent(){
            return Err((PauseBatchError::NotQuiescent,self));
        }
        self.resume_tokens()
    }
    pub fn resume_all_with_queued_work(self,queued:&[usize])
     ->Result<usize,(PauseBatchError,Self)>{
        if queued.len()!=self.pauses.len()||self.pauses.iter().zip(queued).any(|(pause,n)|!pause.is_quiescent_with_queued_work(*n)){
            return Err((PauseBatchError::NotQuiescent,self));
        }
        self.resume_tokens()
    }
    fn resume_tokens(mut self)->Result<usize,(PauseBatchError,Self)>{
        let mut completed=0;
        let mut remaining=std::mem::take(&mut self.pauses).into_iter();
        while let Some(token)=remaining.next(){
            if !token.resume(){
                self.pauses=remaining.collect();
                return Err((PauseBatchError::ResumeInterrupted{completed},self));
            }
            completed+=1;
        }
        Ok(completed)
    }
    /// Cancel a release BEFORE cutover; unlike resume_all, this can
    /// revoke pending pauses while old handlers are still running.
    /// Finish visiting all tokens even if one Actor has terminated.
    pub fn cancel(self)->Result<usize,PauseBatchError>{
        let mut resumed=0;
        let mut failures=false;
        for token in self.pauses{
            if token.resume(){resumed+=1;}else{failures=true;}
        }
        if failures{
            Err(PauseBatchError::ResumeInterrupted{completed:resumed})
        }else{Ok(resumed)}
    }
}
pub struct ActorRef<M: Send + 'static> {
    id: ActorId,
    scheduler: SchedulerHandle,
    mailbox: Arc<Mailbox<M>>,
    runner: Arc<dyn Runnable>,
}
impl<M: Send + 'static> Clone for ActorRef<M> {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            scheduler: self.scheduler.clone(),
            mailbox: Arc::clone(&self.mailbox),
            runner: Arc::clone(&self.runner),
        }
    }
}
impl<M: Send + 'static> ActorRef<M> {
    pub fn id(&self) -> ActorId { self.id }
    /// True only when the Actor is closed AND all handler execution has
    /// returned. Supervisors must use this before publishing a replacement.
    pub fn is_quiescent(&self) -> bool {
        let state = lock(&self.mailbox.state);
        state.exit_published
    }
    /// Subscribe a bounded one-shot exit notification. Registering after
    /// termination delivers the event immediately, without a lost-exit gap.
    /// Notification delivery is nonblocking and may be coalesced if the
    /// consumer's bounded channel is already full; status remains queryable.
    pub fn watch_exit(&self, notify: SyncSender<ActorExit>) -> Result<(), MonitorError> {
        let immediate = {
            let mut state = lock(&self.mailbox.state);
            if state.exit_published {
                state.stop_reason.map(|reason|ActorExit{id:self.id,reason})
            } else {
                state.watchers.push(notify.clone());
                None
            }
        };
        if let Some(event) = immediate {
            let _ = notify.try_send(event);
        }
        Ok(())
    }
    /// Subscribe a detachable, nonblocking control callback to Actor
    /// EXIT (not just close request). The callback runs outside the
    /// mailbox mutex, exactly once if it remains registered at exit.
    /// Parent-linked async cancellations MUST use only try_send/close;
    /// they must never block a scheduler on I/O or another Actor call.
    pub fn watch_exit_callback<F>(&self,callback:F)
     ->Result<ActorExitWatch<M>,MonitorError>
    where F:FnOnce(ActorExit)+Send+'static{
        let mut pending:Option<Box<dyn FnOnce(ActorExit)+Send>>=Some(Box::new(callback));
        // A rejected callback's captured resources may have reentrant
        // Drop logic. Defer error returns until AFTER releasing the
        // mailbox mutex; never destroy those captures under the lock.
        let admission={
            let mut state=lock(&self.mailbox.state);
            if state.exit_published {
                Ok((0,state.stop_reason.map(|reason|ActorExit{id:self.id,reason})))
            } else if let Some(next)=state.next_exit_callback.checked_add(1){
                let id=state.next_exit_callback;
                state.next_exit_callback=next;
                state.exit_callbacks.insert(id,pending.take().expect("owned exit callback"));
                Ok((id,None))
            } else {
                Err(MonitorError::Capacity)
            }
        };
        let (id,immediate)=admission?;
        if let Some(event)=immediate {
            let callback=pending.take().expect("immediate exit callback");
            let outcome=catch_unwind(AssertUnwindSafe(||callback(event)));
            if let Err(payload)=outcome{discard_untrusted(payload);}
        }
        Ok(ActorExitWatch{mailbox:Arc::downgrade(&self.mailbox),id})
    }
    pub fn status(&self) -> ActorStatus {
        let state = lock(&self.mailbox.state);
        ActorStatus {
            pending: state.messages.len(),
            scheduled: state.scheduled,
            closed: state.closed,
            drain_requested: state.drain_requested,
            pause_requested: state.pause_requested,
            paused: state.paused&&state.external_work==0,
            external_work: state.external_work,
            processed: state.processed,
            stop_reason: state.stop_reason,
        }
    }
    /// Register external async/native work atomically against the
    /// Actor's pause request. Admission and pause share ONE mailbox
    /// mutex: no new lease may start after a pause was admitted.
    ///
    /// This is only a lifecycle lease, NOT an I/O executor. The
    /// caller must also hold a CodeImage pin for the old native
    /// callback and drop its guest resources BEFORE the lease.
    pub fn try_begin_external_work(&self)
        ->Result<ActorWorkGuard<M>,ExternalWorkError>{
        self.try_begin_work(false)
    }
    /// Transfer a message that has already left the runtime mailbox to a
    /// cooperating driver, even if a boundary pause was requested meanwhile.
    pub fn try_begin_admitted_work(&self)->Result<ActorWorkGuard<M>,ExternalWorkError>{
        self.try_begin_work(true)
    }
    fn try_begin_work(&self,admitted:bool)->Result<ActorWorkGuard<M>,ExternalWorkError>{
        if self.scheduler.is_stopped(){
            return Err(ExternalWorkError::RuntimeStopped);
        }
        let mut state=lock(&self.mailbox.state);
        if state.closed||(state.drain_requested||state.pause_requested)&&!(admitted&&state.running){
            return Err(ExternalWorkError::Closed);
        }
        if state.external_work>=MAX_ACTOR_EXTERNAL_WORK{
            return Err(ExternalWorkError::Full);
        }
        state.external_work+=1;
        Ok(ActorWorkGuard{mailbox:Arc::clone(&self.mailbox),id:self.id})
    }
    /// Best-effort mailbox headroom for adaptive batching/backpressure.
    /// This is NOT a reservation: other senders may fill the mailbox
    /// immediately after the query. The definitive check happens in
    /// try_send/try_send_batch under the mailbox lock.
    pub fn available_capacity(&self)->usize{
        if self.scheduler.is_stopped(){return 0;}
        let state=lock(&self.mailbox.state);
        if state.closed||state.drain_requested||state.pause_requested{0}else{
            self.mailbox.capacity.saturating_sub(state.messages.len())
        }
    }
    /// Freeze new message admission, process every message already
    /// queued, then enter a LIVE, quiescent Actor state. No exit event
    /// is published, no handler is destroyed and no ActorId changes.
    ///
    /// The caller MUST observe is_paused() before migrating in-memory
    /// state or switching the native code image. This is cooperative:
    /// blocking handlers and external pending async callbacks still
    /// require their own safe-point/side-effect coordination.
    pub fn request_pause_after_drain(&self)
        ->Result<ActorPause<M>,PauseError>{
        self.request_pause(false)
    }
    fn request_pause(&self,freeze_queued:bool)->Result<ActorPause<M>,PauseError>{
        if self.scheduler.is_stopped(){return Err(PauseError::RuntimeStopped);}
        let mut state=lock(&self.mailbox.state);
        if state.closed||state.drain_requested{
            return Err(PauseError::Closed);
        }
        if state.pause_requested{return Err(PauseError::AlreadyPending);}
        let epoch=state.pause_epoch.checked_add(1)
            .ok_or(PauseError::EpochExhausted)?;
        state.pause_epoch=epoch;
        state.pause_requested=true;
        state.freeze_queued=freeze_queued;
        if !state.running&&!state.scheduled&&(state.messages.is_empty()||freeze_queued){
            state.paused=true;
        }
        Ok(ActorPause{
            mailbox:Arc::clone(&self.mailbox),
            scheduler:self.scheduler.clone(),
            runner:Arc::clone(&self.runner),
            id:self.id,
            epoch,
        })
    }
    /// True only after the final queued handler is completed and no
    /// Actor execution token remains. Unlike is_quiescent(), this does
    /// NOT imply terminal exit or release of handler CodeImage pins.
    pub fn is_paused(&self)->bool{
        let state=lock(&self.mailbox.state);
        state.paused&&state.external_work==0&&
        !state.running&&!state.scheduled&&!state.closed
    }
    /// Stop new ingress but run all messages already queued before
    /// publishing the one-shot ExplicitClose event.
    /// This is a cooperative quiescence boundary, not CPU preemption:
    /// an in-flight blocking handler must still return.
    ///
    /// Returns true only for the first graceful drain request.
    pub fn close_after_drain(&self)->bool{
        let notices={
            let mut state=lock(&self.mailbox.state);
            if state.closed||state.drain_requested{return false;}
            state.drain_requested=true;
            if !state.running&&state.messages.is_empty(){
                self.mailbox.closed_fast.store(true,Ordering::Release);
                state.closed=true;
                state.scheduled=false;
                state.stop_reason=Some(StopReason::ExplicitClose);
                take_exit_watchers(&mut state,self.id)
            }else{None}
        };
        publish_exit(notices); // callbacks may re-enter; no lock held
        true
    }
    /// Explicitly close this Actor's message ingress and discard queued
    /// messages. The already executing handler (if any) is NOT interrupted.
    /// Returns false if another stop path already closed the Actor.
    pub fn close(&self) -> bool {
        close_mailbox(&self.mailbox,self.id)
    }
    /// Admission is serialized with the mailbox lock, and scheduler queue
    /// tokens are published before unlocking the admitted message.
    pub fn try_send(&self, message: M) -> Result<(), SendError<M>> {
        if self.scheduler.is_stopped() {
            return Err(SendError::RuntimeStopped(message));
        }
        if self.mailbox.closed_fast.load(Ordering::Acquire) {
            return Err(SendError::Closed(message));
        }
        let mut state = lock(&self.mailbox.state);
        if state.closed||state.drain_requested||state.pause_requested{
            return Err(SendError::Closed(message));
        }
        if state.messages.len() >= self.mailbox.capacity {
            return Err(SendError::Full(message));
        }
        let need_schedule = !state.scheduled;
        if need_schedule {
            state.scheduled = true;
        }
        let idx = state.messages.len();
        state.messages.push_back(message);
        drop(state);
        if need_schedule && !self.scheduler.enqueue(Arc::clone(&self.runner)) {
            let mut state = lock(&self.mailbox.state);
            state.scheduled = false;
            self.mailbox.closed_fast.store(true, Ordering::Release);
            state.closed = true;
            if idx < state.messages.len() {
                if let Some(msg) = state.messages.remove(idx) {
                    return Err(SendError::RuntimeStopped(msg));
                }
            }
        }
        Ok(())
    }

    /// Atomically enqueue a collection of messages in FIFO order.
    /// Admission is ALL-OR-NOTHING and needs a single mailbox lock
    /// acquisition and at most one scheduler token publication.
    /// An empty batch is a no-op, even if the Actor has stopped.
    ///
    /// Capacity counts only queued messages (not the in-flight turn).
    /// Rejected batches return their original Vec without copying any
    /// native payload. This is not a distributed transaction.
    pub fn try_send_batch(&self,messages:Vec<M>)->Result<(),SendBatchError<M>>{
        if messages.is_empty(){return Ok(());}
        if self.scheduler.is_stopped(){
            return Err(SendBatchError::RuntimeStopped(messages));
        }
        if self.mailbox.closed_fast.load(Ordering::Acquire){
            return Err(SendBatchError::Closed(messages));
        }
        let mut state=lock(&self.mailbox.state);
        if state.closed||state.drain_requested||state.pause_requested{
            return Err(SendBatchError::Closed(messages));
        }
        // Use subtraction, never pending+count: attacker-chosen batch
        // lengths must not overflow capacity accounting.
        if messages.len()>self.mailbox.capacity.saturating_sub(state.messages.len()){
            return Err(SendBatchError::Full(messages));
        }
        let need_schedule = !state.scheduled;
        if need_schedule {
            state.scheduled = true;
        }
        let start_len = state.messages.len();
        let count = messages.len();
        state.messages.extend(messages);
        drop(state);
        if need_schedule && !self.scheduler.enqueue(Arc::clone(&self.runner)) {
            let mut state = lock(&self.mailbox.state);
            state.scheduled = false;
            self.mailbox.closed_fast.store(true, Ordering::Release);
            state.closed = true;
            if start_len + count <= state.messages.len() {
                let returned: Vec<M> = state.messages.drain(start_len..start_len + count).collect();
                return Err(SendBatchError::RuntimeStopped(returned));
            }
        }
        Ok(())
    }
}
impl Runtime {
    /// Register process-local cleanup that runs after all Actor mailboxes
    /// have been marked closed, but before scheduler workers are joined.
    /// Registration and shutdown seal are ordered by the actor registry lock.
    /// Hooks must not block on VM scheduler work or panic out of shutdown.
    pub fn register_shutdown_hook<F>(&self,callback:F)->Result<(),RuntimeError>
    where F:FnOnce()+Send+'static{
        let _registry=lock(&self.actors);
        if self.shutdown_requested.load(Ordering::Acquire) ||
            self.scheduler.handle().is_stopped(){
            return Err(RuntimeError::Shutdown);
        }
        lock(&self.shutdown_hooks).push(Box::new(callback));
        Ok(())
    }
    /// Share VM scheduling admission with cooperative Actor continuations.
    /// The handle cannot stop workers or mutate VM lifecycle ownership.
    pub fn scheduler_handle(&self)->SchedulerHandle{
        self.scheduler.handle()
    }
    /// Unique process-local VM instance identity used to fence ActorRefs.
    pub fn instance_id(&self) -> u64 {
        self.instance_id
    }
    /// Claim exclusive Actor system attachment for this VM (1 VM = 1 Actor system).
    pub fn claim_actor_system(&self) -> Result<u64, RuntimeError> {
        if self.shutdown_requested.load(Ordering::Acquire) || self.scheduler.handle().is_stopped() {
            return Err(RuntimeError::Shutdown);
        }
        self.actor_system_attached
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| self.instance_id)
            .map_err(|_| RuntimeError::ActorSystemAlreadyAttached)
    }
    pub fn new(worker_count: usize, messages_per_turn: usize) -> Result<Self, RuntimeError> {
        static NEXT_VM_ID: AtomicU64 = AtomicU64::new(1);
        if worker_count == 0 { return Err(RuntimeError::InvalidWorkerCount); }
        if messages_per_turn == 0 { return Err(RuntimeError::InvalidBudget); }
        let instance_id = NEXT_VM_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            instance_id,
            actor_system_attached: std::sync::atomic::AtomicBool::new(false),
            scheduler: Scheduler::new(worker_count, messages_per_turn),
            shutdown_requested: std::sync::atomic::AtomicBool::new(false),
            next_slot: AtomicU64::new(1),
            actors: Mutex::new(ActorRegistry {
                entries: Vec::new(),
                next_compact_at: 65_536,
            }),
            shutdown_hooks: Mutex::new(Vec::new()),
        })
    }
    pub fn spawn<M, F>(&self, capacity: usize, handler: F) -> Result<ActorRef<M>, RuntimeError>
    where
        M: Send + 'static,
        F: FnMut(M, &ActorContext) -> ActorDecision + Send + 'static,
    {
        if capacity == 0 { return Err(RuntimeError::InvalidMailboxCapacity); }
        if self.shutdown_requested.load(Ordering::Acquire) ||
           self.scheduler.handle().is_stopped(){
            return Err(RuntimeError::Shutdown);
        }
        let id = ActorId {
            slot: self.next_slot.try_update(
                Ordering::Relaxed, Ordering::Relaxed,
                |current| current.checked_add(1),
            ).map_err(|_| RuntimeError::ActorIdExhausted)?,
            generation: 1,
        };
        let mailbox = Arc::new(Mailbox {
            state: Mutex::new(MailboxState {
                messages: VecDeque::new(),
                scheduled: false,
                closed: false,
                processed: 0,
                stop_reason: None,
                running: false,
                drain_requested: false,
                pause_requested:false,
                freeze_queued:false,
                paused:false,
                external_work:0,
                pause_epoch:0,
                exit_published: false,
                draining: 0,
                watchers: Vec::new(),
                exit_callbacks: HashMap::new(),
                next_exit_callback:1,
            }),
            closed_fast: std::sync::atomic::AtomicBool::new(false),
            capacity,
        });
        let task=Arc::new(ActorTask {
            mailbox: Arc::clone(&mailbox),
            handler: Mutex::new(handler),
            id,
        });
        let shutdown: Arc<dyn ShutdownActor> = task.clone();
        let runner: Arc<dyn Runnable> = task;
        {
            let mut actors=lock(&self.actors);
            // Shutdown takes this same mutex before draining the registry.
            // A spawn that raced past the initial fast check must still
            // fail rather than register an Actor after the shutdown sweep.
            if self.shutdown_requested.load(Ordering::Acquire) ||
               self.scheduler.handle().is_stopped(){
                return Err(RuntimeError::Shutdown);
            }
            if actors.entries.len() >= actors.next_compact_at {
                actors.entries.retain(|actor| actor.strong_count() > 0);
                actors.next_compact_at = actors.entries.len().saturating_mul(2).max(65_536);
            }
            actors.entries.push(Arc::downgrade(&shutdown));
        }
        Ok(ActorRef {
            id, scheduler: self.scheduler.handle(), mailbox, runner,
        })
    }
    /// First close all Actor mailboxes and drop queued payloads; only
    /// then wait for scheduler workers. Waiting for threads first could
    /// hold large backlogs and pinned native images for as long as a
    /// handler blocks. Exit notifications are still delayed until the
    /// currently executing handler finishes.
    ///
    /// This does not forcibly interrupt a blocking native handler.
    fn seal_actor_admission(&self)->Vec<Weak<dyn ShutdownActor>>{
        let mut actors=lock(&self.actors);
        self.shutdown_requested.store(true,Ordering::Release);
        actors.next_compact_at = 65_536;
        std::mem::take(&mut actors.entries)
    }
    pub fn shutdown(&mut self) {
        let actors=self.seal_actor_admission();
        let mut live=Vec::new();
        let mut finish=Vec::new();
        // Phase 1: mark ALL mailboxes closed. No queued payload Drop or
        // supervisor callback may run during the registration sweep.
        for actor in actors {
            if let Some(actor)=actor.upgrade(){
                if let Some(finalize)=actor.begin_shutdown(){
                    finish.push(finalize);
                }
                live.push(actor);
            }
        }
        // Phase 2: run registered VM resource cleanup after every Actor
        // has been sealed, before waiting for worker threads. Guest hooks
        // and their panic payloads are destroyed outside internal locks.
        let hooks=std::mem::take(&mut *lock(&self.shutdown_hooks));
        for hook in hooks{
            if let Err(payload)=catch_unwind(AssertUnwindSafe(hook)){
                discard_untrusted(payload);
            }
        }
        // Phase 3: release abandoned messages and publish terminal
        // notifications. Even reentrant callbacks now observe every
        // sibling Actor as closed.
        for finalize in finish {finalize();}
        drop(live);
        // Phase 4: wait for already executing handler turns to finish.
        self.scheduler.shutdown();
    }
}
impl Drop for Runtime {
    fn drop(&mut self) { self.shutdown(); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn until(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate() {
            assert!(Instant::now() < deadline, "timed out waiting for actor state");
            thread::yield_now();
        }
    }

    #[test]
    fn vm_shutdown_hook_sees_closed_actor_and_runs_exactly_once(){
        let mut vm=Vm::new(1,1).unwrap();
        let actor=vm.spawn(2,|_:u8,_|ActorDecision::Continue).unwrap();
        let seen=Arc::new(AtomicUsize::new(0));
        let seen_by_hook=Arc::clone(&seen);
        let watcher=actor.clone();
        vm.register_shutdown_hook(move||{
            assert!(watcher.status().closed,
                "VM hooks run after the Actor close sweep");
            seen_by_hook.fetch_add(1,Ordering::SeqCst);
        }).unwrap();
        vm.shutdown();
        vm.shutdown();
        assert_eq!(seen.load(Ordering::SeqCst),1);
        assert!(matches!(
            vm.register_shutdown_hook(||{}),Err(RuntimeError::Shutdown)
        ));
    }
    #[test]
    fn vm_shutdown_hook_panic_does_not_skip_later_cleanup(){
        let mut vm=Vm::new(1,1).unwrap();
        let seen=Arc::new(AtomicUsize::new(0));
        vm.register_shutdown_hook(||panic!("guest cleanup failed")).unwrap();
        let later=Arc::clone(&seen);
        vm.register_shutdown_hook(move||{
            later.fetch_add(1,Ordering::SeqCst);
        }).unwrap();
        vm.shutdown();
        assert_eq!(seen.load(Ordering::SeqCst),1);
    }

    #[test]
    fn vm_public_entry_point_runs_actor_messages(){
        let mut vm=Vm::new(2,8).unwrap();
        let processed=Arc::new(AtomicUsize::new(0));
        let seen=Arc::clone(&processed);
        let actor=vm.spawn(16,move |_:u32,_|{
            seen.fetch_add(1,Ordering::SeqCst);
            ActorDecision::Continue
        }).unwrap();
        for i in 0..12{actor.try_send(i).unwrap();}
        until(||actor.status().processed==12);
        assert_eq!(processed.load(Ordering::SeqCst),12);
        vm.shutdown();
    }

    #[test]
    fn vm_shutdown_seal_prevents_actor_registration_after_registry_drain(){
        let mut vm=Vm::new(2,1).unwrap();
        let actor=vm.spawn(4,|_:u8,_|ActorDecision::Continue).unwrap();
        let drained=vm.seal_actor_admission();
        assert_eq!(drained.len(),1);
        assert!(matches!(vm.spawn(4,|_:u8,_|ActorDecision::Continue),
            Err(RuntimeError::Shutdown)));
        // Simulate the remainder of shutdown, closing all Actors from
        // the snapshot. No post-seal Actor may escape the closed set.
        for entry in drained{
            if let Some(handle)=entry.upgrade(){
                if let Some(finalize)=handle.begin_shutdown(){finalize();}
            }
        }
        assert!(actor.status().closed);
        vm.shutdown();
    }

    #[test]
    fn concurrent_vm_spawn_cannot_escape_shutdown_admission_fence(){
        let vm=Arc::new(Vm::new(2,1).unwrap());
        let registration=Arc::clone(&vm);
        // Force the spawn to wait for the same registry mutex that
        // shutdown uses, then seal registration while it is contended.
        let held=lock(&vm.actors);
        let (ready_tx,ready_rx)=mpsc::channel();
        let worker=thread::spawn(move||{
            ready_tx.send(()).unwrap();
            registration.spawn(4,|_:u8,_|ActorDecision::Continue)
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // The worker may still pass the early check but must recheck
        // shutdown_requested after it acquires actors mutex.
        vm.shutdown_requested.store(true,Ordering::Release);
        drop(held);
        assert!(matches!(worker.join().unwrap(),Err(RuntimeError::Shutdown)));
        let mut vm=match Arc::try_unwrap(vm){Ok(vm)=>vm,Err(_)=>panic!("VM leaked")};
        vm.shutdown();
    }

    #[test]
    fn validates_configuration() {
        assert!(matches!(
            Runtime::new(0, 1),
            Err(RuntimeError::InvalidWorkerCount)
        ));
        assert!(matches!(
            Runtime::new(1, 0),
            Err(RuntimeError::InvalidBudget)
        ));
        let runtime = Runtime::new(1, 1).unwrap();
        assert!(matches!(
            runtime.spawn::<u8, _>(0, |_, _| ActorDecision::Continue),
            Err(RuntimeError::InvalidMailboxCapacity)
        ));
    }

    #[test]
    fn graceful_drain_retains_handler_stop_reason_and_one_notification(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(4,move |_:u64,_|{
            entered_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Stop
        }).unwrap();
        let (tx,rx)=mpsc::sync_channel(2);
        actor.watch_exit(tx).unwrap();
        actor.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        actor.try_send(2).unwrap();
        assert!(actor.close_after_drain());
        resume_tx.send(()).unwrap();
        let exit=rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(exit.reason,StopReason::HandlerStopped);
        assert!(actor.is_quiescent());
        assert_eq!(actor.status().processed,1);
        assert_eq!(actor.status().pending,0);
        assert!(rx.try_recv().is_err());
        runtime.shutdown();
    }
    #[test]
    fn graceful_drain_retains_panic_reason_and_discards_remaining_backlog(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(4,move |_:u64,_|->ActorDecision{
            entered_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            panic!("simulated crashing Actor handler");
        }).unwrap();
        let (tx,rx)=mpsc::sync_channel(2);
        actor.watch_exit(tx).unwrap();
        actor.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        actor.try_send(2).unwrap();
        assert!(actor.close_after_drain());
        resume_tx.send(()).unwrap();
        let exit=rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(exit.reason,StopReason::Panicked);
        assert!(actor.is_quiescent());
        assert_eq!(actor.status().processed,0);
        assert_eq!(actor.status().pending,0);
        assert!(rx.try_recv().is_err());
        runtime.shutdown();
    }
    #[test]
    fn pause_after_drain_preserves_actor_identity_and_no_exit_is_emitted(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (release_tx,release_rx)=mpsc::channel();
        let actor=runtime.spawn(3,move |number:u64,_|{
            entered_tx.send(number).unwrap();
            release_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let id=actor.id();
        let (notify,events)=mpsc::sync_channel(1);
        actor.watch_exit(notify).unwrap();
        actor.try_send(1).unwrap();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(2)),Ok(1));
        actor.try_send_batch(vec![2,3]).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert_eq!(pause.actor_id(),id);
        assert!(matches!(actor.request_pause_after_drain(),
            Err(PauseError::AlreadyPending)));
        assert!(actor.status().pause_requested);
        assert!(!actor.is_paused());
        assert_eq!(actor.available_capacity(),0);
        assert_eq!(actor.try_send(4),Err(SendError::Closed(4)));
        release_tx.send(()).unwrap();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(2)),Ok(2));
        release_tx.send(()).unwrap();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(2)),Ok(3));
        release_tx.send(()).unwrap();
        let deadline=Instant::now()+Duration::from_secs(3);
        while !actor.is_paused(){
            assert!(Instant::now()<deadline);
            thread::yield_now();
        }
        assert_eq!(actor.id(),id);
        assert!(pause.is_quiescent());
        assert!(!actor.status().closed);
        assert_eq!(actor.status().processed,3);
        assert!(events.try_recv().is_err());
        assert!(pause.resume());
        assert!(!actor.is_paused());
        actor.try_send(5).unwrap();
        assert_eq!(entered_rx.recv_timeout(Duration::from_secs(2)),Ok(5));
        release_tx.send(()).unwrap();
        until(||actor.status().processed==4);
        runtime.shutdown();
    }
    #[test]
    fn final_slice_token_release_cannot_strand_pending_pause(){
        let mut vm=Vm::new(1,1).unwrap();
        let actor=vm.spawn(2,|_:u8,_|ActorDecision::Continue).unwrap();
        // Model precisely the race: pause admission observes a queued
        // scheduling token even though the last message was consumed,
        // then the final budget epilogue releases that token.
        {
            let mut state=lock(&actor.mailbox.state);
            state.scheduled=true;
        }
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        assert!(!settle_actor_slice(&actor.mailbox));
        assert!(pause.is_quiescent());
        assert!(pause.resume());
        assert!(!actor.status().pause_requested);
        vm.shutdown();
    }

    #[test]
    fn budget_exhaustion_publishes_pause_after_last_queued_message(){
        let mut vm=Vm::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (finish_tx,finish_rx)=mpsc::channel();
        let actor=vm.spawn(2,move|_:u8,_|{
            entered_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        actor.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        finish_tx.send(()).unwrap();
        until(||pause.is_quiescent());
        let status=actor.status();
        assert_eq!(status.pending,0);
        assert_eq!(status.processed,1);
        assert!(!status.scheduled);
        assert!(status.paused);
        assert_eq!(actor.try_send(2),Err(SendError::Closed(2)));
        assert!(pause.resume());
        actor.try_send(3).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        finish_tx.send(()).unwrap();
        until(||actor.status().processed==2);
        vm.shutdown();
    }

    #[test]
    fn pause_tokens_reject_numerically_equal_ids_from_other_runtimes(){
        let mut first_runtime=Runtime::new(1,1).unwrap();
        let mut second_runtime=Runtime::new(1,1).unwrap();
        let first=first_runtime.spawn(
            3,|_:u64,_|ActorDecision::Continue
        ).unwrap();
        let second=second_runtime.spawn(
            3,|_:u64,_|ActorDecision::Continue
        ).unwrap();
        assert_eq!(first.id(),second.id());
        let token=second.request_pause_after_drain().unwrap();
        assert!(token.belongs_to(&second));
        assert!(!token.belongs_to(&first));
        assert!(token.resume());
        let group=ActorPauseBatch::acquire(&[&first,&second]).unwrap();
        assert_eq!(group.len(),2);
        assert!(group.all_quiescent());
        assert!(matches!(group.resume_all(),Ok(2)));
        first_runtime.shutdown();
        second_runtime.shutdown();
    }
    #[test]
    fn external_work_blocks_pause_safepoint_until_finished(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let lease=actor.try_begin_external_work().unwrap();
        assert_eq!(actor.status().external_work,1);
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        assert!(!actor.is_paused());
        assert_eq!(actor.try_begin_external_work().err(),
            Some(ExternalWorkError::Closed));
        drop(lease);
        assert!(pause.is_quiescent());
        assert_eq!(actor.status().external_work,0);
        assert!(pause.resume());
        assert!(actor.try_send(3).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn concurrent_external_admission_and_pause_have_one_linearization_order(){
        use std::sync::Barrier;
        let mut runtime=Runtime::new(2,1).unwrap();
        let actor=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        for _ in 0..64{
            let start=Arc::new(Barrier::new(2));
            let gate=Arc::clone(&start);
            let producer=actor.clone();
            let worker=thread::spawn(move||{
                gate.wait();
                producer.try_begin_external_work()
            });
            start.wait();
            let pause=actor.request_pause_after_drain().unwrap();
            match worker.join().unwrap(){
                Ok(lease)=>{
                    // The lease won the inbox mutex, so the pause
                    // MUST wait until that old async operation ends.
                    assert_eq!(actor.status().external_work,1);
                    assert!(!pause.is_quiescent());
                    lease.complete();
                }
                Err(ExternalWorkError::Closed)=>{
                    // The pause won: no new work may enter it.
                    assert_eq!(actor.status().external_work,0);
                }
                Err(error)=>panic!("unexpected external admission error: {error:?}"),
            }
            assert!(pause.is_quiescent());
            assert!(pause.resume());
        }
        assert_eq!(actor.status().external_work,0);
        runtime.shutdown();
    }
    #[test]
    fn terminal_actor_exit_is_delayed_until_external_native_work_finishes(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let (watch,events)=mpsc::sync_channel(1);
        actor.watch_exit(watch).unwrap();
        let lease=actor.try_begin_external_work().unwrap();
        assert!(actor.close());
        assert!(!actor.is_quiescent());
        assert!(events.try_recv().is_err());
        drop(lease);
        assert_eq!(events.recv_timeout(Duration::from_secs(2)).unwrap().reason,
            StopReason::ExplicitClose);
        assert!(actor.is_quiescent());
        runtime.shutdown();
    }
    #[test]
    fn external_work_lease_can_complete_after_actor_shutdown(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(1,|_:u64,_|ActorDecision::Continue).unwrap();
        let lease=actor.try_begin_external_work().unwrap();
        let (watch,events)=mpsc::sync_channel(1);
        actor.watch_exit(watch).unwrap();
        runtime.shutdown();
        assert!(!actor.is_quiescent());
        assert_eq!(actor.try_begin_external_work().err(),
            Some(ExternalWorkError::RuntimeStopped));
        lease.complete();
        assert_eq!(events.recv_timeout(Duration::from_secs(2)).unwrap().reason,
            StopReason::ExplicitClose);
        assert!(actor.is_quiescent());
    }
    #[test]
    fn pause_batch_preflights_duplicate_ids_without_freezing_any_actor(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        assert!(matches!(
            ActorPauseBatch::acquire(&[&actor,&actor]),
            Err(PauseBatchError::DuplicateActor)
        ));
        assert!(!actor.status().pause_requested);
        assert!(actor.try_send(1).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn pause_batch_failed_acquisition_cancels_previous_pauses(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let healthy=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        let closed=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        assert!(closed.close());
        assert!(matches!(
            ActorPauseBatch::acquire(&[&healthy,&closed]),
            Err(PauseBatchError::Pause(PauseError::Closed))
        ));
        assert!(!healthy.status().pause_requested);
        assert!(healthy.try_send(7).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn pause_batch_retains_tokens_until_all_actors_have_drained(){
        let mut runtime=Runtime::new(2,1).unwrap();
        let idle=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let busy=runtime.spawn(4,move |_:u64,_|{
            entered_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        busy.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let batch=ActorPauseBatch::acquire(&[&idle,&busy]).unwrap();
        assert_eq!(batch.len(),2);
        assert!(!batch.all_quiescent());
        let batch=match batch.resume_all(){
            Err((PauseBatchError::NotQuiescent,remaining))=>remaining,
            _=>panic!("batch should remain frozen until both handlers complete"),
        };
        assert!(idle.status().pause_requested);
        assert!(busy.status().pause_requested);
        resume_tx.send(()).unwrap();
        until(||batch.all_quiescent());
        assert!(matches!(batch.resume_all(),Ok(2)));
        assert!(idle.try_send(3).is_ok());
        assert!(busy.try_send(4).is_ok());
        resume_tx.send(()).unwrap();
        runtime.shutdown();
    }
    #[test]
    fn pause_batch_explicit_cancel_reopens_pending_handlers(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let a=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let b=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let group=ActorPauseBatch::acquire(&[&a,&b]).unwrap();
        assert!(group.all_quiescent());
        assert_eq!(group.cancel(),Ok(2));
        assert!(a.try_send(1).is_ok());
        assert!(b.try_send(2).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn handler_panic_during_pause_invalidates_capability_and_publishes_exit(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (release_tx,release_rx)=mpsc::channel();
        let actor=runtime.spawn(3,move |_:u64,_|->ActorDecision{
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            panic!("guest handler stopped during pending upgrade");
        }).unwrap();
        let (exit_tx,exit_rx)=mpsc::sync_channel(1);
        actor.watch_exit(exit_tx).unwrap();
        actor.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        release_tx.send(()).unwrap();
        let exit=exit_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(exit.reason,StopReason::Panicked);
        assert!(!pause.is_quiescent());
        assert!(!pause.resume());
        assert_eq!(actor.try_send(2),Err(SendError::Closed(2)));
        runtime.shutdown();
    }
    #[test]
    fn cancel_pending_pause_never_spawns_duplicate_scheduler_tokens(){
        let mut runtime=Runtime::new(2,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let active=Arc::new(AtomicUsize::new(0));
        let peak=Arc::new(AtomicUsize::new(0));
        let a=Arc::clone(&active);
        let p=Arc::clone(&peak);
        let actor=runtime.spawn(5,move |n:u64,_|{
            let count=a.fetch_add(1,Ordering::SeqCst)+1;
            p.fetch_max(count,Ordering::SeqCst);
            entered_tx.send(n).unwrap();
            resume_rx.recv().unwrap();
            a.fetch_sub(1,Ordering::SeqCst);
            ActorDecision::Continue
        }).unwrap();
        actor.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        actor.try_send(2).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        assert!(pause.resume()); // cancels before old queued turns finish
        actor.try_send(3).unwrap();
        resume_tx.send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        resume_tx.send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        resume_tx.send(()).unwrap();
        until(||actor.status().processed==3);
        assert_eq!(peak.load(Ordering::SeqCst),1,
            "canceling pause cannot schedule a concurrent handler");
        runtime.shutdown();
    }
    #[test]
    fn forgotten_pause_capability_fails_closed_until_actor_is_closed(){
        let mut runtime=Runtime::new(1,2).unwrap();
        let actor=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        drop(pause);
        assert!(actor.is_paused());
        assert_eq!(actor.try_send(1),Err(SendError::Closed(1)));
        assert!(matches!(actor.request_pause_after_drain(),
            Err(PauseError::AlreadyPending)));
        assert!(actor.close());
        assert!(actor.is_quiescent());
        runtime.shutdown();
    }
    #[test]
    fn idle_pause_is_reversible_without_scheduling_a_handler(){
        let mut runtime=Runtime::new(1,2).unwrap();
        let actor=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(actor.is_paused());
        assert_eq!(actor.status().processed,0);
        assert_eq!(actor.try_send_batch(vec![1,2]),
            Err(SendBatchError::Closed(vec![1,2])));
        assert!(pause.resume());
        assert!(actor.try_send(3).is_ok());
        until(||actor.status().processed==1);
        runtime.shutdown();
    }
    #[test]
    fn close_overrides_pause_and_cannot_be_resumed(){
        let mut runtime=Runtime::new(1,2).unwrap();
        let actor=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(actor.is_paused());
        assert!(actor.close());
        assert!(!pause.resume());
        assert!(!actor.is_paused());
        assert!(actor.is_quiescent());
        runtime.shutdown();
    }
    #[test]
    fn graceful_drain_completes_admitted_messages_before_one_exit(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let (started_tx,started_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(4,move |n:u32,_|{
            started_tx.send(n).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let (exits,events)=mpsc::sync_channel(2);
        actor.watch_exit(exits).unwrap();
        actor.try_send(10).unwrap();
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)),Ok(10));
        actor.try_send_batch(vec![20,30]).unwrap();
        assert!(actor.close_after_drain());
        assert!(!actor.close_after_drain());
        assert!(actor.status().drain_requested);
        assert!(!actor.status().closed);
        assert_eq!(actor.available_capacity(),0);
        assert_eq!(actor.try_send(40),Err(SendError::Closed(40)));
        assert_eq!(actor.try_send_batch(vec![50]),
            Err(SendBatchError::Closed(vec![50])));
        resume_tx.send(()).unwrap();
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)),Ok(20));
        resume_tx.send(()).unwrap();
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(2)),Ok(30));
        resume_tx.send(()).unwrap();
        let exit=events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(exit.reason,StopReason::ExplicitClose);
        assert!(actor.is_quiescent());
        assert_eq!(actor.status().processed,3);
        assert!(actor.status().closed);
        assert!(events.try_recv().is_err());
        runtime.shutdown();
    }
    #[test]
    fn idle_graceful_close_notifies_without_scheduling_a_turn(){
        let mut runtime=Runtime::new(1,2).unwrap();
        let actor=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let (tx,rx)=mpsc::sync_channel(1);
        actor.watch_exit(tx).unwrap();
        assert!(actor.close_after_drain());
        assert!(!actor.close_after_drain());
        assert!(actor.is_quiescent());
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap().reason,
           StopReason::ExplicitClose);
        assert_eq!(actor.status().processed,0);
        assert_eq!(actor.try_send(9),Err(SendError::Closed(9)));
        runtime.shutdown();
    }
    #[test]
    fn immediate_close_can_override_a_blocked_graceful_drain(){
        struct Msg(Arc<AtomicUsize>);
        impl Drop for Msg{
            fn drop(&mut self){self.0.fetch_add(1,Ordering::SeqCst);}
        }
        let mut runtime=Runtime::new(1,1).unwrap();
        let (started_tx,started_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(4,move |_:Msg,_|{
            started_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let released=Arc::new(AtomicUsize::new(0));
        assert!(actor.try_send(Msg(Arc::clone(&released))).is_ok());
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(actor.try_send(Msg(Arc::clone(&released))).is_ok());
        assert!(actor.close_after_drain());
        assert!(actor.close());
        assert_eq!(released.load(Ordering::SeqCst),1);
        resume_tx.send(()).unwrap();
        until(||actor.is_quiescent());
        assert_eq!(released.load(Ordering::SeqCst),2);
        assert_eq!(actor.status().processed,1);
        runtime.shutdown();
    }
    #[test]
    fn batch_send_enqueues_in_order_and_releases_exactly_once(){
        let mut runtime=Runtime::new(2,3).unwrap();
        let (tx,rx)=mpsc::channel::<u64>();
        let actor=runtime.spawn(64,move |value:u64,_|{
            tx.send(value).unwrap();
            ActorDecision::Continue
        }).unwrap();
        actor.try_send_batch((0..32).collect()).unwrap();
        let values=(0..32).map(|_|rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(values,(0..32).collect::<Vec<_>>());
        until(||actor.status().processed==32);
        assert_eq!(actor.status().pending,0);
        runtime.shutdown();
    }
    #[test]
    fn available_capacity_is_bounded_and_not_a_reservation(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let (started_tx,started_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(3,move |_:u64,_|{
            started_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        assert_eq!(actor.available_capacity(),3);
        actor.try_send(1).unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(actor.available_capacity(),3);
        actor.try_send_batch(vec![2,3]).unwrap();
        assert_eq!(actor.available_capacity(),1);
        actor.try_send(4).unwrap();
        assert_eq!(actor.available_capacity(),0);
        assert_eq!(actor.try_send(5),Err(SendError::Full(5)));
        assert!(actor.close());
        assert_eq!(actor.available_capacity(),0);
        resume_tx.send(()).unwrap();
        runtime.shutdown();
        assert_eq!(actor.available_capacity(),0);
    }
    #[test]
    fn batch_admission_full_is_atomic_and_preserves_original_messages(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (release_tx,release_rx)=mpsc::channel();
        let actor=runtime.spawn(2,move |_:u64,_|{
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        actor.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        actor.try_send_batch(vec![2,3]).unwrap();
        let pending=actor.status().pending;
        assert_eq!(pending,2);
        let rejected=actor.try_send_batch(vec![4,5]);
        assert_eq!(rejected,Err(SendBatchError::Full(vec![4,5])));
        assert_eq!(actor.status().pending,pending);
        release_tx.send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        release_tx.send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        release_tx.send(()).unwrap();
        until(||actor.status().processed==3);
        runtime.shutdown();
    }
    #[test]
    fn rejected_batch_native_payloads_drop_outside_mailbox_lock(){
        struct Reenter {
            owner:Option<ActorRef<Reenter>>,
            dropped:Arc<AtomicUsize>,
        }
        impl Drop for Reenter{
            fn drop(&mut self){
                if let Some(actor)=&self.owner{
                    assert_eq!(actor.status().pending,1);
                }
                self.dropped.fetch_add(1,Ordering::SeqCst);
            }
        }
        let mut runtime=Runtime::new(1,1).unwrap();
        let (started_tx,started_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(1,move |_:Reenter,_|{
            started_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let dropped=Arc::new(AtomicUsize::new(0));
        assert!(actor.try_send(Reenter{owner:None,dropped:Arc::clone(&dropped)}).is_ok());
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(actor.try_send(Reenter{owner:None,dropped:Arc::clone(&dropped)}).is_ok());
        let batch=vec![
            Reenter{owner:Some(actor.clone()),dropped:Arc::clone(&dropped)},
            Reenter{owner:Some(actor.clone()),dropped:Arc::clone(&dropped)},
        ];
        let rejected=actor.try_send_batch(batch).unwrap_err().into_messages();
        assert_eq!(actor.status().pending,1);
        drop(rejected); // must be safe to reenter the same mailbox
        assert_eq!(dropped.load(Ordering::SeqCst),2);
        resume_tx.send(()).unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        resume_tx.send(()).unwrap();
        until(||actor.status().processed==2);
        runtime.shutdown();
        assert_eq!(dropped.load(Ordering::SeqCst),4);
    }
    #[test]
    fn batch_returns_original_payloads_after_close_or_runtime_stop(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(3,|_:String,_|ActorDecision::Continue).unwrap();
        assert_eq!(actor.try_send_batch(Vec::new()),Ok(()));
        assert!(actor.close());
        let rejected=actor.try_send_batch(vec!["one".into(),"two".into()]);
        assert!(matches!(&rejected,Err(SendBatchError::Closed(messages))
            if messages==&vec!["one".to_string(),"two".to_string()]));
        runtime.shutdown();
        let rejected=actor.try_send_batch(vec!["three".into()]);
        assert_eq!(rejected,Err(SendBatchError::RuntimeStopped(vec!["three".into()])));
        assert_eq!(actor.try_send_batch(Vec::new()),Ok(()));
    }
    #[test]
    fn runtime_shutdown_closes_heterogeneous_live_actors_and_exit_watchers() {
        let mut runtime=Runtime::new(2,8).unwrap();
        let integer=runtime.spawn(8,|_:u64,_|ActorDecision::Continue).unwrap();
        let boolean=runtime.spawn(8,|_:bool,_|ActorDecision::Continue).unwrap();
        let (tx,rx)=mpsc::sync_channel(4);
        integer.watch_exit(tx.clone()).unwrap();
        boolean.watch_exit(tx).unwrap();
        runtime.shutdown();
        assert!(integer.status().closed);
        assert!(boolean.status().closed);
        assert!(integer.is_quiescent() && boolean.is_quiescent());
        let exits=[rx.recv_timeout(Duration::from_secs(1)).unwrap(),
                   rx.recv_timeout(Duration::from_secs(1)).unwrap()];
        assert!(exits.iter().any(|x|x.id==integer.id() &&
                    x.reason==StopReason::ExplicitClose));
        assert!(exits.iter().any(|x|x.id==boolean.id() &&
                    x.reason==StopReason::ExplicitClose));
        assert!(matches!(integer.try_send(1),Err(SendError::RuntimeStopped(1))));
        // Idempotent: no double exit publication.
        runtime.shutdown();
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn actor_may_initiate_own_runtime_shutdown_without_self_join() {
        let holder=Arc::new(Mutex::new(None::<Runtime>));
        let caller=Arc::clone(&holder);
        let (finished_tx,finished_rx)=mpsc::channel();
        let runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(4,move |_:(),_|{
            let mut runtime=lock(&caller).take().expect("runtime registered");
            runtime.shutdown();
            finished_tx.send(()).unwrap();
            ActorDecision::Continue
        }).unwrap();
        let (exit_tx,exit_rx)=mpsc::sync_channel(2);
        actor.watch_exit(exit_tx).unwrap();
        *lock(&holder)=Some(runtime);
        assert!(actor.try_send(()).is_ok());
        finished_rx.recv_timeout(Duration::from_secs(5))
            .expect("self-shutdown must not join the running worker");
        let exit=exit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(exit.id,actor.id());
        assert_eq!(exit.reason,StopReason::ExplicitClose);
        assert!(actor.is_quiescent());
        assert!(matches!(actor.try_send(()),Err(SendError::RuntimeStopped(()))));
    }
    #[test]
    fn panicking_queued_message_destructors_do_not_block_remaining_drains(){
        struct Msg {
            cleaned:Arc<AtomicUsize>,
            bad:bool,
        }
        impl Drop for Msg{
            fn drop(&mut self){
                self.cleaned.fetch_add(1,Ordering::SeqCst);
                if self.bad{panic!("simulated native guest message destructor");}
            }
        }
        let mut runtime=Runtime::new(1,1).unwrap();
        let (started_tx,started_rx)=mpsc::channel();
        let (release_tx,release_rx)=mpsc::channel();
        let actor=runtime.spawn(8,move |_:Msg,_|{
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let cleaned=Arc::new(AtomicUsize::new(0));
        assert!(actor.try_send(Msg{cleaned:Arc::clone(&cleaned),bad:false}).is_ok());
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(actor.try_send(Msg{cleaned:Arc::clone(&cleaned),bad:true}).is_ok());
        assert!(actor.try_send(Msg{cleaned:Arc::clone(&cleaned),bad:false}).is_ok());
        let (exit_tx,exit_rx)=mpsc::sync_channel(1);
        actor.watch_exit(exit_tx).unwrap();
        let closer=actor.clone();
        let thread=thread::spawn(move||closer.close());
        assert!(thread.join().unwrap());
        assert_eq!(cleaned.load(Ordering::SeqCst),2);
        assert!(!actor.is_quiescent());
        release_tx.send(()).unwrap();
        let exit=exit_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(exit.reason,StopReason::ExplicitClose);
        assert!(actor.is_quiescent());
        runtime.shutdown();
        assert_eq!(cleaned.load(Ordering::SeqCst),3);
    }
    #[test]
    fn immediate_exit_callback_nested_panic_does_not_escape_supervisor(){
        struct BadPayload;
        impl Drop for BadPayload{
            fn drop(&mut self){panic!("nested callback panic cleanup");}
        }
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(4,|_:(),_|ActorDecision::Continue).unwrap();
        assert!(actor.close());
        assert!(actor.is_quiescent());
        let watch=actor.watch_exit_callback(|_|{
            std::panic::panic_any(BadPayload);
        }).unwrap();
        drop(watch);
        assert!(actor.is_quiescent());
        runtime.shutdown();
    }
    #[test]
    fn handler_panic_payload_drop_may_panic_without_stranding_exit(){
        struct NestedPanic;
        impl Drop for NestedPanic{
            fn drop(&mut self){panic!("nested payload destructor panic");}
        }
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(8,move |_:(),_|{
            std::panic::panic_any(NestedPanic);
        }).unwrap();
        let (exit_tx,exit_rx)=mpsc::sync_channel(1);
        actor.watch_exit(exit_tx).unwrap();
        assert!(actor.try_send(()).is_ok());
        let event=exit_rx.recv_timeout(Duration::from_secs(2))
            .expect("Actor must retire after nested panic payload drop");
        assert_eq!(event.reason,StopReason::Panicked);
        assert!(actor.is_quiescent());
        runtime.shutdown();
    }
    #[test]
    fn shutdown_closes_all_sibling_mailboxes_before_any_exit_callback(){
        let mut runtime=Runtime::new(1,1).unwrap();
        let first=runtime.spawn(4,|_:u8,_|ActorDecision::Continue).unwrap();
        let second=runtime.spawn(4,|_:String,_|ActorDecision::Continue).unwrap();
        let first_b=second.clone();
        let (notified_tx,notified_rx)=mpsc::channel();
        let _watch=first.watch_exit_callback(move |_|{
            // If exit callbacks ran during the first sweep, this
            // second typed Actor might still have an open mailbox.
            assert!(first_b.status().closed);
            notified_tx.send(()).unwrap();
        }).unwrap();
        runtime.shutdown();
        notified_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(first.is_quiescent()&&second.is_quiescent());
    }
    #[test]
    fn queued_actor_messages_are_released_before_shutdown_joins_blocked_worker(){
        struct Message {
            destructor:Option<mpsc::Sender<()>>,
        }
        impl Drop for Message {
            fn drop(&mut self) {
                if let Some(notify)=self.destructor.take(){
                    notify.send(()).unwrap();
                }
            }
        }
        let mut runtime=Runtime::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(4,move |_:Message,_|{
            entered_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let (released_tx,released_rx)=mpsc::channel();
        assert!(actor.try_send(Message{destructor:None}).is_ok());
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(actor.try_send(Message{
            destructor:Some(released_tx)
        }).is_ok());
        let shutdown=thread::spawn(move||runtime.shutdown());
        // The queued message's destructor must run before the
        // blocked handler is resumed or the worker could be joined.
        released_rx.recv_timeout(Duration::from_secs(2))
            .expect("shutdown did not release queued messages promptly");
        assert!(actor.status().closed);
        assert!(!actor.is_quiescent());
        resume_tx.send(()).unwrap();
        shutdown.join().unwrap();
        assert!(actor.is_quiescent());
    }
    #[test]
    fn runtime_shutdown_drops_queued_messages_outside_mailbox_lock() {
        struct Msg {
            dropped:Arc<AtomicUsize>,
            query:Option<ActorRef<Msg>>,
        }
        impl Drop for Msg {
            fn drop(&mut self){
                if let Some(actor)=self.query.take(){
                    assert!(actor.status().closed);
                    self.dropped.fetch_add(1,Ordering::SeqCst);
                }
            }
        }
        let mut runtime=Runtime::new(1,1).unwrap();
        let (started_tx,started_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let actor=runtime.spawn(8,move |_:Msg,_|{
            started_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let dropped=Arc::new(AtomicUsize::new(0));
        assert!(actor.try_send(Msg{dropped:Arc::clone(&dropped),query:None}).is_ok());
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(actor.try_send(Msg{dropped:Arc::clone(&dropped),query:Some(actor.clone())}).is_ok());
        let shutdown_handle=runtime.scheduler.handle();
        let thread=thread::spawn(move||{
            runtime.shutdown();
        });
        // Do not release the current handler until the scheduler's
        // admission fence has closed. Otherwise the queued message
        // could run before shutdown and make this test nondeterministic.
        until(||shutdown_handle.is_stopped());
        resume_tx.send(()).unwrap();
        thread.join().unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst),1);
        assert!(actor.is_quiescent());
    }
    #[test]
    fn actor_id_exhaustion_never_wraps_to_an_old_address() {
        let runtime = Runtime::new(1, 1).unwrap();
        runtime.next_slot.store(u64::MAX - 1, Ordering::Relaxed);
        let last = runtime.spawn(1, |_:u8, _| ActorDecision::Continue).unwrap();
        assert_eq!(last.id().slot, u64::MAX - 1);
        assert_eq!(last.id().generation, 1);
        assert!(matches!(
            runtime.spawn(1, |_:u8, _| ActorDecision::Continue),
            Err(RuntimeError::ActorIdExhausted),
        ));
    }
    #[test]
    fn processes_fifo_and_exposes_id() {
        let runtime = Runtime::new(2, 3).unwrap();
        let (tx, rx) = mpsc::channel();
        let actor = runtime
            .spawn(32, move |n: usize, ctx| {
                tx.send((n, ctx.id)).unwrap();
                ActorDecision::Continue
            })
            .unwrap();
        for n in 0..20 {
            actor.try_send(n).unwrap();
        }
        for n in 0..20 {
            let (received, id) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(received, n);
            assert_eq!(id, actor.id());
        }
        until(|| actor.status().processed == 20);
    }

    #[test]
    fn explicit_close_drops_pending_messages_outside_the_mailbox_lock() {
        struct ReenterOnDrop(ActorRef<GuardedMessage>);
        // The payload exists only to be DROPPED outside the mailbox lock;
        // reading it would defeat the point of the test.
        struct GuardedMessage(#[allow(dead_code)] Option<Box<ReenterOnDrop>>);
        impl Drop for ReenterOnDrop {
            fn drop(&mut self) {
                // Deadlocks if the abandoned message is destroyed while
                // the Actor mailbox mutex remains locked.
                let _ = self.0.status();
            }
        }
        let runtime = Runtime::new(1, 1).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let actor = runtime.spawn(2, move |_msg: GuardedMessage, _| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        assert!(actor.try_send(GuardedMessage(None)).is_ok());
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(actor.try_send(GuardedMessage(Some(Box::new(ReenterOnDrop(actor.clone()))))).is_ok());
        assert!(actor.close());
        assert!(!actor.close());
        assert_eq!(actor.status().stop_reason, Some(StopReason::ExplicitClose));
        assert_eq!(actor.status().pending, 0);
        release_tx.send(()).unwrap();
    }
    #[test]
    fn bounded_backpressure_preserves_rejected_payload() {
        let runtime = Runtime::new(1, 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let actor = runtime
            .spawn(1, move |n: i32, _| {
                if n == 1 {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
                ActorDecision::Continue
            })
            .unwrap();
        actor.try_send(1).unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        actor.try_send(2).unwrap();
        assert_eq!(actor.try_send(3), Err(SendError::Full(3)));
        release_tx.send(()).unwrap();
        until(|| actor.status().processed == 2);
    }

    #[test]
    fn a_single_actor_is_never_dispatched_concurrently() {
        let runtime = Runtime::new(4, 8).unwrap();
        let running = Arc::new(AtomicUsize::new(0));
        let count = Arc::new(AtomicUsize::new(0));
        let active = Arc::clone(&running);
        let done = Arc::clone(&count);
        let actor = runtime
            .spawn(4096, move |_: (), _| {
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0);
                thread::yield_now();
                active.fetch_sub(1, Ordering::SeqCst);
                done.fetch_add(1, Ordering::SeqCst);
                ActorDecision::Continue
            })
            .unwrap();
        let mut senders = Vec::new();
        for _ in 0..4 {
            let address = actor.clone();
            senders.push(thread::spawn(move || {
                for _ in 0..500 {
                    address.try_send(()).unwrap();
                }
            }));
        }
        for sender in senders {
            sender.join().unwrap();
        }
        until(|| count.load(Ordering::SeqCst) == 2000);
        assert_eq!(actor.status().stop_reason, None);
    }

    #[test]
    fn panic_isolated_and_actor_closed() {
        let runtime = Runtime::new(1, 4).unwrap();
        let broken = runtime
            .spawn(2, |_: (), _| -> ActorDecision {
                panic!("expected failure")
            })
            .unwrap();
        broken.try_send(()).unwrap();
        until(|| broken.status().closed);
        assert_eq!(broken.status().stop_reason, Some(StopReason::Panicked));
        assert_eq!(broken.try_send(()), Err(SendError::Closed(())));
        let (tx, rx) = mpsc::channel();
        let healthy = runtime
            .spawn(2, move |_: (), _| {
                tx.send(()).unwrap();
                ActorDecision::Continue
            })
            .unwrap();
        healthy.try_send(()).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn actor_stop_and_runtime_shutdown() {
        let mut runtime = Runtime::new(1, 1).unwrap();
        let actor = runtime
            .spawn(1, |_: (), _| ActorDecision::Stop)
            .unwrap();
        actor.try_send(()).unwrap();
        until(|| actor.status().closed);
        assert_eq!(
            actor.status().stop_reason,
            Some(StopReason::HandlerStopped)
        );
        assert_eq!(actor.try_send(()), Err(SendError::Closed(())));
        runtime.shutdown();
        assert_eq!(actor.try_send(()), Err(SendError::RuntimeStopped(())));
    }

    #[test]
    fn exit_watch_reports_exactly_once_after_handler_returns() {
        let runtime = Runtime::new(2, 1).unwrap();
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let actor = runtime.spawn(2, move |_: (), _| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        let (exit_tx, exit_rx) = mpsc::sync_channel(1);
        actor.watch_exit(exit_tx).unwrap();
        actor.try_send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!actor.is_quiescent());
        assert!(actor.close());
        assert!(!actor.is_quiescent());
        assert!(matches!(exit_rx.try_recv(),Err(mpsc::TryRecvError::Empty)));
        release_tx.send(()).unwrap();
        let event=exit_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(event,ActorExit{id:actor.id(),reason:StopReason::ExplicitClose});
        assert!(actor.is_quiescent());
        // Receiving the event can race with dropping the one-shot sender.
        // Require eventual disconnect, not a second event or an open channel.
        assert_eq!(exit_rx.recv_timeout(Duration::from_secs(2)),Err(mpsc::RecvTimeoutError::Disconnected));
        let (late_tx, late_rx)=mpsc::sync_channel(1);
        actor.watch_exit(late_tx).unwrap();
        assert_eq!(late_rx.recv_timeout(Duration::from_secs(2)).unwrap(),event);
    }

    #[test]
    fn exit_watch_reports_handler_panic_without_polling() {
        let runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(1,|_:(),_| -> ActorDecision{panic!("boom")}).unwrap();
        let (tx,rx)=mpsc::sync_channel(1);
        actor.watch_exit(tx).unwrap();
        actor.try_send(()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            ActorExit{id:actor.id(),reason:StopReason::Panicked});
        assert!(actor.is_quiescent());
    }

    #[test]
    fn detachable_exit_callbacks_do_not_accumulate_and_observe_shutdown_once(){
        use std::sync::atomic::{AtomicUsize,Ordering};
        let runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(2,|_:(),_|ActorDecision::Continue).unwrap();
        let fired=Arc::new(AtomicUsize::new(0));
        for _ in 0..2048{
            let count=Arc::clone(&fired);
            let subscription=actor.watch_exit_callback(move |_|{
                count.fetch_add(1,Ordering::SeqCst);
            }).unwrap();
            drop(subscription);
        }
        let count=Arc::clone(&fired);
        let active=actor.watch_exit_callback(move |event|{
            assert_eq!(event.reason,StopReason::ExplicitClose);
            count.fetch_add(1,Ordering::SeqCst);
        }).unwrap();
        assert!(actor.close());
        assert_eq!(fired.load(Ordering::SeqCst),1);
        drop(active);
        let count=Arc::clone(&fired);
        let late=actor.watch_exit_callback(move |_|{
            count.fetch_add(1,Ordering::SeqCst);
        }).unwrap();
        drop(late);
        assert_eq!(fired.load(Ordering::SeqCst),2);
    }
    #[test]
    fn exit_watchers_scale_beyond_legacy_1024_limit() {
        let runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(1,|_:(),_|ActorDecision::Continue).unwrap();
        let mut receivers=Vec::new();
        for _ in 0..2048 {
            let (tx,rx)=mpsc::sync_channel(1);
            actor.watch_exit(tx).unwrap();
            receivers.push(rx);
        }
        assert!(actor.close());
        for rx in receivers {
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap().id,actor.id());
        }
    }

    #[test]
    fn exit_watch_never_precedes_abandoned_message_destructors() {
        use std::sync::atomic::{AtomicBool,Ordering};
        struct SlowDrop(Arc<AtomicBool>,Arc<AtomicBool>);
        impl Drop for SlowDrop {
            fn drop(&mut self) {
                self.0.store(true,Ordering::Release);
                while !self.1.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
        let runtime=Runtime::new(1,1).unwrap();
        let (busy_tx,busy_rx)=mpsc::sync_channel(1);
        let (allow_tx,allow_rx)=mpsc::sync_channel(1);
        let blocker=runtime.spawn(1,move|_:(),_|{
            busy_tx.send(()).unwrap();
            allow_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        blocker.try_send(()).unwrap();
        busy_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // A single worker cannot dequeue this second Actor's message.
        let actor=runtime.spawn(2,|_:SlowDrop,_|ActorDecision::Continue).unwrap();
        let started=Arc::new(AtomicBool::new(false));
        let release=Arc::new(AtomicBool::new(false));
        assert!(actor.try_send(SlowDrop(Arc::clone(&started),Arc::clone(&release))).is_ok());
        let (event_tx,event_rx)=mpsc::sync_channel(1);
        actor.watch_exit(event_tx).unwrap();
        let other=actor.clone();
        let closer=thread::spawn(move||other.close());
        let until=Instant::now()+Duration::from_secs(3);
        while !started.load(Ordering::Acquire){
            assert!(Instant::now()<until);thread::yield_now();
        }
        assert!(!actor.is_quiescent());
        assert!(matches!(event_rx.try_recv(),Err(mpsc::TryRecvError::Empty)));
        release.store(true,Ordering::Release);
        assert!(closer.join().unwrap());
        assert_eq!(event_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            ActorExit{id:actor.id(),reason:StopReason::ExplicitClose});
        assert!(actor.is_quiescent());
        allow_tx.send(()).unwrap();
    }

    #[test]
    fn panic_payload_destructor_may_reenter_actor_status_without_deadlock() {
        struct Reenter(Arc<Mutex<Option<ActorRef<()>>>>);
        impl Drop for Reenter {
            fn drop(&mut self) {
                let actor=lock(&self.0).clone();
                if let Some(actor)=actor {
                    let _=actor.status();
                }
            }
        }
        let runtime=Runtime::new(1,1).unwrap();
        let cell=Arc::new(Mutex::new(None));
        let capture=Arc::clone(&cell);
        let actor=runtime.spawn(1,move|_:(),_| -> ActorDecision{
            std::panic::panic_any(Reenter(Arc::clone(&capture)))
        }).unwrap();
        *lock(&cell)=Some(actor.clone());
        let (tx,rx)=mpsc::sync_channel(1);
        actor.watch_exit(tx).unwrap();
        actor.try_send(()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            ActorExit{id:actor.id(),reason:StopReason::Panicked});
        assert!(actor.is_quiescent());
    }
}
