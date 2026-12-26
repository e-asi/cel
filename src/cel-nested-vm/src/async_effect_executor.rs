//! Adapter from a claimed source-level `.cer await` effect into the bounded
//! Host worker pool. Blocking provider calls never run on Actor workers.
//! This is a transient process-local path, not a durable effect journal.
use std::panic::{catch_unwind,AssertUnwindSafe,resume_unwind};
use std::sync::Arc;
use cel_async_vm::AwaitRequest;
use cel_effects_executor::{EffectHandle,SubmitError};
use crate::async_wake::PendingEffect;
use crate::wait_registry::{WaitError,WaitRegistry,Wake};

/// Owned result of an external effect that has ALREADY executed.
/// Moving this receipt or retrying admission never invokes the provider.
/// On backpressure, the caller retains the exact original reply bytes.
pub struct CompletedEffectReply{
    registry:Arc<WaitRegistry>,
    ticket:crate::wait_registry::WaitTicket,
    correlation_id:u128,
    bytes:Vec<u8>,
}
impl CompletedEffectReply{
    /// Construct an owned completed result inside the Host runtime.
    pub(crate) fn new(registry:Arc<WaitRegistry>,
        ticket:crate::wait_registry::WaitTicket,
        correlation_id:u128,bytes:Vec<u8>)->Self{
        Self{registry,ticket,correlation_id,bytes}
    }
    pub fn ticket(&self)->crate::wait_registry::WaitTicket{self.ticket}
    pub fn correlation_id(&self)->u128{self.correlation_id}
    pub fn bytes(&self)->&[u8]{&self.bytes}
    /// Successful admission transfers the reply bytes into WaitRegistry.
    /// Any failure returns the same receipt for retry or reconciliation.
    /// UnknownTicket/AlreadySignalled are NOT safe to retry indefinitely.
    pub fn try_deliver(self)->Result<Wake,(WaitError,Self)>{
        let Self{registry,ticket,correlation_id,bytes}=self;
        match registry.try_complete_rpc_ticket_owned(ticket,correlation_id,bytes){
            Ok(wake)=>Ok(wake),
            Err((error,bytes))=>Err((error,Self{
                registry,ticket,correlation_id,bytes,
            })),
        }
    }
    /// Transfer ownership to a durable Host result journal. A consumer
    /// must preserve ticket, correlation ID AND original result together.
    pub fn into_parts(self)->(crate::wait_registry::WaitTicket,u128,Vec<u8>){
        (self.ticket,self.correlation_id,self.bytes)
    }
}

/// Failure of automatic admission and in-process custody.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum CustodyError{
    Delivery(WaitError),
    Store(crate::retained_reply_queue::StoreError),
}

/// Submit an already claimed source effect and automatically hold a reply
/// when the registry's retained reply-byte budget is temporarily full.
/// Other errors (stale ticket, cancellation, deadline) and custody capacity
/// failures return the original receipt to `on_unstored` for reconciliation.
///
/// This queue is volatile. An operator must explicitly drain it to durable
/// storage before shutdown if completed results cannot be lost.
pub fn try_submit_source_effect_custodied<F,R>(
    handle:&EffectHandle,registry:Arc<WaitRegistry>,effect:PendingEffect,
    custody:Arc<crate::retained_reply_queue::RetainedReplyQueue>,
    execute:F,on_unstored:R
)->Result<(),SubmitError>
where
    F:FnOnce(AwaitRequest)->Vec<u8>+Send+'static,
    R:FnOnce(CustodyError,CompletedEffectReply)+Send+'static,
{
    try_submit_source_effect_retained(handle,registry,effect,execute,
        move|reply|{
            match reply.try_deliver(){
                Ok(_)=>{},
                Err((WaitError::BufferFull,reply))=>{
                    if let Err((error,reply))=custody.try_store(reply){
                        on_unstored(CustodyError::Store(error),reply);
                    }
                },
                Err((error,reply))=>
                    on_unstored(CustodyError::Delivery(error),reply),
            }
        },
    )
}

/// A queued request still belongs to the host but has not entered a
/// transport. If the bounded queue rejects it (or a queued closure is
/// discarded), Drop wins the pre-submission cancel transition.
struct QueuedIntent {
    registry:Arc<WaitRegistry>,
    effect:Option<PendingEffect>,
}
impl Drop for QueuedIntent {
    fn drop(&mut self){
        if let Some(effect)=self.effect.take(){
            let _=effect.cancel_before_submission(&self.registry);
        }
    }
}

/// Submit one already-claimed source-level request to the bounded blocking
/// executor. The worker checks the final submission gate *after* dequeue,
/// so an expired or cancelled queued request cannot start provider work.
///
/// `execute` must use provider-side idempotency keyed by the correlation ID
/// where the external system supports it. The callback's return bytes must
/// be a canonical `cel_schema::Value` encoding for the awaiting plan.
///
/// `on_reply` owns the completion-admission result, including rejected
/// reply bytes on backpressure. It MUST arrange reconciliation/retry of the
/// same completed result, not rerun `execute`.
///
/// When the worker panics, the waiting ticket is cancelled before the
/// panic is rethrown to the worker pool's supervision boundary.
/// The caller must not hold an Actor scheduler lock while submitting.
pub fn try_submit_source_effect<F,R>(
    handle:&EffectHandle, registry:Arc<WaitRegistry>, effect:PendingEffect,
    execute:F, on_reply:R
)->Result<(),SubmitError>
where
    F:FnOnce(AwaitRequest)->Vec<u8>+Send+'static,
    R:FnOnce(Result<Wake,(WaitError,Vec<u8>)>)+Send+'static,
{
    // Compatibility path: the callback receives the raw result. Prefer
    // the retained-reply API when the Host can journal deferred results.
    try_submit_source_effect_retained(
        handle,registry,effect,execute,move|receipt|{
            match receipt.try_deliver(){
                Ok(wake)=>on_reply(Ok(wake)),
                Err((error,receipt))=>{
                    let (_,_,bytes)=receipt.into_parts();
                    on_reply(Err((error,bytes)));
                }
            }
        },
    )
}

/// Prefer this adapter when replies may meet bounded-registry backpressure.
/// The worker hands off a CompletedEffectReply, not an already-attempted
/// completion: the Host decides whether to admit, journal or reconcile it.
/// The callback MUST take ownership and preserve undelivered results.
pub fn try_submit_source_effect_retained<F,R>(
    handle:&EffectHandle, registry:Arc<WaitRegistry>, effect:PendingEffect,
    execute:F, on_reply:R
)->Result<(),SubmitError>
where
    F:FnOnce(AwaitRequest)->Vec<u8>+Send+'static,
    R:FnOnce(CompletedEffectReply)+Send+'static,
{
    let mut queued=QueuedIntent{registry,effect:Some(effect)};
    handle.try_submit(move||{
        let Some(intent)=queued.effect.as_ref() else{return;};
        if !intent.begin_submission(&queued.registry){
            // QueuedIntent::drop only cancels still-Claimed intents.
            return;
        }
        let effect=queued.effect.take().expect("checked effect ownership");
        let outcome=catch_unwind(AssertUnwindSafe(||execute(effect.request)));
        match outcome {
            Ok(bytes)=>{
                on_reply(CompletedEffectReply::new(
                    Arc::clone(&queued.registry),
                    effect.ticket,effect.correlation_id,bytes,
                ));
            }
            Err(panic)=>{
                // The external outcome after submission may be uncertain.
                // Cancel only the local waiter; never replay this effect.
                let _=queued.registry.cancel(effect.ticket);
                resume_unwind(panic);
            }
        }
    })
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::sync::atomic::{AtomicBool,Ordering};
    use std::time::{Duration,Instant};
    use std::thread;
    use cel_code_lifetime::CodeImage;
    use cel_effects_executor::EffectExecutor;
    use cel_scheduler::Scheduler;
    use cel_schema::{decode,encode,Value};
    use celc_parser::{parse,Item};
    use celc_continuation::lower;
    use crate::async_wake::{AsyncWakeTask,AsyncOutcome,AsyncWakeError};

    fn task(waits:&Arc<WaitRegistry>,namespace:u64)->Arc<AsyncWakeTask>{
        let ast=parse("async query():i64 -> n:i64=await fetch(),return n.")
            .unwrap();
        let Item::Function(function)=&ast.items[0] else{panic!();};
        AsyncWakeTask::new(waits,Arc::new(CodeImage::new(
            21,[21;32],1,()
        )),Arc::new(lower(function).unwrap()),1,vec![],
        namespace,Duration::from_secs(10)).unwrap()
    }
    fn claim(task:&AsyncWakeTask)->PendingEffect{
        let until=Instant::now()+Duration::from_secs(5);
        loop{
            if let Some(effect)=task.take_effect(){return effect;}
            assert!(!task.is_finished());
            assert!(Instant::now()<until);
            thread::yield_now();
        }
    }
    fn finished(task:&AsyncWakeTask)->AsyncOutcome{
        let until=Instant::now()+Duration::from_secs(5);
        loop{
            if task.is_finished(){return task.take_result().unwrap();}
            assert!(Instant::now()<until);
            thread::yield_now();
        }
    }
    #[test]
    fn queued_source_await_runs_on_worker_and_resumes_exact_ticket(){
        let mut scheduler=Scheduler::new(1,2);
        let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
        let mut pool=EffectExecutor::new(1,2).unwrap();
        let job=task(&waits,470);
        job.start().unwrap();
        let effect=claim(&job);
        let callback=Arc::new(AtomicBool::new(false));
        let called=Arc::clone(&callback);
        try_submit_source_effect(&pool.handle(),Arc::clone(&waits),effect,
            |_request|encode(&Value::I64(19)).unwrap(),
            move|result|{
                assert_eq!(result,Ok(Wake::Scheduled));
                called.store(true,Ordering::Release);
            }).unwrap();
        let AsyncOutcome::Complete(reply)=finished(&job) else{panic!();};
        assert_eq!(decode(&reply).unwrap(),Value::I64(19));
        pool.shutdown();
        assert!(callback.load(Ordering::Acquire));
        assert_eq!(waits.stats().registered,0);
        scheduler.shutdown();
    }
    #[test]
    fn cancelled_queued_intent_is_never_executed_after_worker_pickup(){
        use std::sync::mpsc;
        let mut scheduler=Scheduler::new(1,2);
        let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
        let mut pool=EffectExecutor::new(1,2).unwrap();
        let (entered_tx,entered_rx)=mpsc::sync_channel(1);
        let (release_tx,release_rx)=mpsc::sync_channel(1);
        pool.handle().try_submit(move||{
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let job=task(&waits,472);
        job.start().unwrap();
        let effect=claim(&job);
        let called=Arc::new(AtomicBool::new(false));
        let marker=Arc::clone(&called);
        try_submit_source_effect(&pool.handle(),Arc::clone(&waits),effect,
            move|_|{
                marker.store(true,Ordering::Release);
                encode(&Value::I64(123)).unwrap()
            },|_|panic!("cancelled effect must not deliver a reply")).unwrap();
        job.cancel();
        release_tx.send(()).unwrap();
        pool.shutdown();
        assert_eq!(finished(&job),
            AsyncOutcome::Failed(AsyncWakeError::Cancelled));
        assert!(!called.load(Ordering::Acquire));
        assert_eq!(waits.stats().registered,0);
        scheduler.shutdown();
    }
    #[test]
    fn custodied_executor_retains_backpressured_reply_for_manual_reconciliation(){
        use crate::retained_reply_queue::RetainedReplyQueue;
        let mut scheduler=Scheduler::new(1,2);
        let waits=Arc::new(WaitRegistry::with_reply_budget(
            scheduler.handle(),2,1).unwrap());
        let custody=Arc::new(RetainedReplyQueue::new(2,1024).unwrap());
        let mut pool=EffectExecutor::new(1,2).unwrap();
        let job=task(&waits,474);
        job.start().unwrap();
        let effect=claim(&job);
        let expected=effect.correlation_id;
        try_submit_source_effect_custodied(
            &pool.handle(),Arc::clone(&waits),effect,Arc::clone(&custody),
            |_|encode(&Value::I64(44)).unwrap(),
            |_,_|panic!("custody has ample budget; receipt must be stored"),
        ).unwrap();
        pool.shutdown();
        assert_eq!(custody.stats().entries,1);
        let receipt=custody.take_oldest().unwrap();
        assert_eq!(receipt.correlation_id(),expected);
        assert_eq!(decode(receipt.bytes()).unwrap(),Value::I64(44));
        assert_eq!(custody.stats().bytes,0);
        job.cancel();
        assert_eq!(finished(&job),AsyncOutcome::Failed(AsyncWakeError::Cancelled));
        scheduler.shutdown();
    }

    #[test]
    fn retained_reply_preserves_bytes_after_backpressure_without_reexecution(){
        use std::sync::mpsc;
        let mut scheduler=Scheduler::new(1,2);
        // Small aggregate reply budget intentionally rejects the encoded i64.
        let waits=Arc::new(WaitRegistry::with_reply_budget(
            scheduler.handle(),2,1).unwrap());
        let mut pool=EffectExecutor::new(1,2).unwrap();
        let job=task(&waits,473);
        job.start().unwrap();
        let effect=claim(&job);
        let original_ticket=effect.ticket;
        let original_id=effect.correlation_id;
        let provider_calls=Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls=Arc::clone(&provider_calls);
        let (tx,rx)=mpsc::sync_channel(1);
        try_submit_source_effect_retained(
            &pool.handle(),Arc::clone(&waits),effect,
            move|_|{
                calls.fetch_add(1,Ordering::SeqCst);
                encode(&Value::I64(123)).unwrap()
            },
            move|reply|{
                assert_eq!(reply.ticket(),original_ticket);
                assert_eq!(reply.correlation_id(),original_id);
                let original=reply.bytes().to_vec();
                let (error,rejected)=reply.try_deliver().unwrap_err();
                assert_eq!(error,WaitError::BufferFull);
                assert_eq!(rejected.bytes(),original.as_slice());
                assert!(tx.send(rejected).is_ok());
            },
        ).unwrap();
        let rejected=rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(provider_calls.load(Ordering::SeqCst),1);
        let (ticket,id,bytes)=rejected.into_parts();
        assert_eq!((ticket,id),(original_ticket,original_id));
        assert_eq!(decode(&bytes).unwrap(),Value::I64(123));
        // Explicitly abort the source wait; the completed result cannot
        // be delivered under the intentionally impossible byte budget.
        job.cancel();
        assert_eq!(finished(&job),AsyncOutcome::Failed(AsyncWakeError::Cancelled));
        pool.shutdown();
        assert_eq!(provider_calls.load(Ordering::SeqCst),1);
        scheduler.shutdown();
    }

    #[test]
    fn closed_pool_rejection_cancels_claimed_request_without_provider_call(){
        let mut scheduler=Scheduler::new(1,2);
        let waits=Arc::new(WaitRegistry::new(scheduler.handle(),2).unwrap());
        let mut pool=EffectExecutor::new(1,1).unwrap();
        pool.shutdown();
        let job=task(&waits,471);
        job.start().unwrap();
        let effect=claim(&job);
        let called=Arc::new(AtomicBool::new(false));
        let marker=Arc::clone(&called);
        assert_eq!(try_submit_source_effect(
            &pool.handle(),Arc::clone(&waits),effect,
            move|_|{marker.store(true,Ordering::Release);vec![]},
            |_|panic!("rejected effect must not deliver a reply")),
            Err(SubmitError::Closed));
        assert_eq!(finished(&job),
            AsyncOutcome::Failed(AsyncWakeError::Cancelled));
        assert!(!called.load(Ordering::Acquire));
        assert_eq!(waits.stats().registered,0);
        scheduler.shutdown();
    }
}
