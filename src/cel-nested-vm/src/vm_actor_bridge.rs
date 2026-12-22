//! Process-local bridge from the cel VM Actor mailbox to a typed,
//! CodeImage-pinned recursive Actor Handler. This is a deliberately
//! bounded synchronous-turn bridge, not the async continuation dispatcher.
use std::sync::{Arc,mpsc};
use cel_code_lifetime::CodeImage;
use cel_runtime::{ActorContext,ActorDecision,ActorRef,RuntimeError,SendError,Vm};
use cel_schema::Value as WireValue;
use celc_mir::sum_layout::Value;
use crate::Fault;
use crate::actor::{ActorPlan,ActorStore};
use crate::native::NativeEntrypoint;

/// Sends exactly one terminal result. If a queued Actor message is
/// discarded during VM shutdown before its Handler runs, dropping this
/// owner sends Cancelled instead of silently disconnecting the receiver.
/// No mailbox/scheduler lock is held during destruction.
type DirectCallback = Box<dyn FnOnce(Result<Option<Value>,Fault>) + Send>;

enum ReplyChannel{
    Wire(mpsc::Sender<Result<WireValue,Fault>>),
    WireSlot(crate::completion_slot::OneShotSender<Result<WireValue,Fault>>),
    LocalSlot(crate::completion_slot::OneShotSender<Result<Option<Value>,Fault>>),
    Callback(std::cell::Cell<Option<DirectCallback>>),
    Discard,
}
impl std::fmt::Debug for ReplyChannel{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        match self{
            Self::Wire(_)|Self::WireSlot(_)=>f.write_str("Wire"),
            Self::LocalSlot(_)=>f.write_str("Local"),
            Self::Callback(_)=>f.write_str("Callback"),
            Self::Discard=>f.write_str("Discard"),
        }
    }
}
#[derive(Debug)]
pub struct VmActorReply{
    sender:ReplyChannel,
    completed:std::cell::Cell<bool>,
    #[cfg(windows)]
    caller_cpu:Option<(u16,u8)>,
}
impl From<mpsc::Sender<Result<WireValue,Fault>>> for VmActorReply{
    fn from(sender:mpsc::Sender<Result<WireValue,Fault>>)->Self{
        Self{sender:ReplyChannel::Wire(sender),completed:std::cell::Cell::new(false),
            #[cfg(windows)] caller_cpu:None}
    }
}
impl VmActorReply{
    pub(crate) fn discard()->Self{
        Self{sender:ReplyChannel::Discard,completed:std::cell::Cell::new(true),
            #[cfg(windows)] caller_cpu:None}
    }
    pub(crate) fn wire_slot(sender:crate::completion_slot::OneShotSender<Result<WireValue,Fault>>)->Self{
        Self{sender:ReplyChannel::WireSlot(sender),completed:std::cell::Cell::new(false),
            #[cfg(windows)] caller_cpu:None}
    }
    pub(crate) fn local_slot(sender:crate::completion_slot::OneShotSender<Result<Option<Value>,Fault>>)->Self{
        Self{sender:ReplyChannel::LocalSlot(sender),completed:std::cell::Cell::new(false),
            #[cfg(windows)] caller_cpu:None}
    }
    pub(crate) fn callback(f:impl FnOnce(Result<Option<Value>,Fault>)+Send+'static)->Self{
        Self{sender:ReplyChannel::Callback(std::cell::Cell::new(Some(Box::new(f)))),completed:std::cell::Cell::new(false),
            #[cfg(windows)] caller_cpu:None}
    }
    #[cfg(windows)]
    pub(crate) fn note_caller_cpu(&mut self) {
        self.caller_cpu=Some(cel_scheduler::current_cpu());
    }
    pub(crate) fn is_local(&self)->bool{
        matches!(self.sender,ReplyChannel::LocalSlot(_)|ReplyChannel::Callback(_))
    }
    pub(crate) fn is_callback(&self)->bool{
        matches!(self.sender,ReplyChannel::Callback(_))
    }
    pub(crate) fn is_discard(&self)->bool{
        matches!(self.sender,ReplyChannel::Discard)
    }
    pub(crate) fn send_local(&self,value:Result<Option<Value>,Fault>){
        if self.completed.replace(true){return;}
        match &self.sender{
            ReplyChannel::LocalSlot(sender)=>{let _=sender.send_ref(value);},
            ReplyChannel::Callback(cb)=>{if let Some(f)=cb.take(){f(value);}},
            _=>{},
        }
    }
    pub(crate) fn send_error(&self,fault:Fault){
        if self.completed.replace(true){return;}
        match &self.sender{
            ReplyChannel::Wire(sender)=>{let _=sender.send(Err(fault));},
            ReplyChannel::WireSlot(sender)=>{let _=sender.send_ref(Err(fault));},
            ReplyChannel::LocalSlot(sender)=>{let _=sender.send_ref(Err(fault));},
            ReplyChannel::Callback(cb)=>{if let Some(f)=cb.take(){f(Err(fault));}},
            ReplyChannel::Discard=>{},
        }
    }
    pub fn send(&self,value:Result<WireValue,Fault>)
      ->Result<(),mpsc::SendError<Result<WireValue,Fault>>>{
        if self.completed.replace(true){
            return Err(mpsc::SendError(value));
        }
        match &self.sender{
            ReplyChannel::Wire(sender)=>{
                #[cfg(windows)]
                let notify=self.caller_cpu.is_some_and(|cpu|cpu==cel_scheduler::current_cpu());
                #[cfg(not(windows))]
                let notify=true;
                let sent=sender.send(value);
                if notify&&sent.is_ok(){cel_scheduler::host_reply_sent_on_caller_cpu();}
                sent
            },
            ReplyChannel::WireSlot(sender)=>{
                #[cfg(windows)]
                let notify=self.caller_cpu.is_some_and(|cpu|cpu==cel_scheduler::current_cpu());
                #[cfg(not(windows))]
                let notify=true;
                let sent=sender.send_ref(value);
                if notify&&sent.is_ok(){cel_scheduler::host_reply_sent_on_caller_cpu();}
                sent
            },
            ReplyChannel::LocalSlot(sender)=>{
                if let Err(fault)=value{let _=sender.send_ref(Err(fault));}
                Ok(())
            },
            ReplyChannel::Callback(cb)=>{
                if let Err(fault)=value{if let Some(f)=cb.take(){f(Err(fault));}}
                Ok(())
            },
            ReplyChannel::Discard=>Ok(()),
        }
    }
}
impl Drop for VmActorReply{
    fn drop(&mut self){
        if !self.completed.replace(true){
            match &mut self.sender{
                ReplyChannel::Wire(sender)=>{let _=sender.send(Err(Fault::Cancelled));},
                ReplyChannel::WireSlot(sender)=>{let _=sender.send(Err(Fault::Cancelled));},
                ReplyChannel::LocalSlot(sender)=>{let _=sender.send(Err(Fault::Cancelled));},
                ReplyChannel::Callback(cb)=>{if let Some(f)=cb.take(){f(Err(Fault::Cancelled));}},
                ReplyChannel::Discard=>{},
            }
        }
    }
}
/// VM Actor requests own a one-shot reply. Dropped mailbox items
/// report cancellation even when they never reached the Handler.
#[derive(Debug)]
pub struct VmActorCall{
    pub handler_id:u32,
    pub arguments:Vec<Value>,
    pub reply:VmActorReply,
}
impl VmActorCall{
    /// Convert a plain channel into the VM's one-shot completion owner.
    /// Once admitted, even a dropped, unexecuted mailbox request will
    /// deliver an explicit cancellation to its waiting caller.
    pub fn new(
        handler_id:u32,arguments:Vec<Value>,
        reply:mpsc::Sender<Result<WireValue,Fault>>,
    )->Self{
        Self{handler_id,arguments,reply:reply.into()}
    }
    pub(crate) fn new_slot(
        handler_id:u32,arguments:Vec<Value>,
        reply:crate::completion_slot::OneShotSender<Result<WireValue,Fault>>,
    )->Self{
        Self{handler_id,arguments,reply:VmActorReply::wire_slot(reply)}
    }
    /// Local Actor-to-Actor call delivering `Option<Value>` directly without wire round-trip.
    pub(crate) fn local_slot(
        handler_id:u32,arguments:Vec<Value>,
        reply:crate::completion_slot::OneShotSender<Result<Option<Value>,Fault>>,
    )->Self{
        Self{handler_id,arguments,reply:VmActorReply::local_slot(reply)}
    }
    /// Local Actor-to-Actor call delivering `Option<Value>` directly via a completion callback.
    pub(crate) fn local_callback(
        handler_id:u32,arguments:Vec<Value>,
        on_done:impl FnOnce(Result<Option<Value>,Fault>)+Send+'static,
    )->Self{
        Self{handler_id,arguments,reply:VmActorReply::callback(on_done)}
    }
    /// Fire-and-forget local send without allocating a reply channel.
    pub(crate) fn fire_and_forget(handler_id:u32,arguments:Vec<Value>)->Self{
        Self{handler_id,arguments,reply:VmActorReply::discard()}
    }
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum VmActorBridgeError{
    Invalid(Fault),
    Runtime(RuntimeError),
    InvalidBudget,
}
#[derive(Clone,Copy)]
enum Engine{Cranelift,Native(NativeEntrypoint)}
pub struct VmActorBridge{
    actor:ActorRef<VmActorCall>,
    store:Arc<ActorStore>,
}
impl VmActorBridge{
    /// A short, bounded Cranelift Actor turn. Every message is serialized by the
    /// VM Actor token and published with the ActorStore revision fence.
    pub fn spawn(
        vm:&Vm,mailbox_capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,
        max_steps:usize,
    )->Result<Self,VmActorBridgeError>{
        Self::start(vm,mailbox_capacity,plan,image,initial,max_steps,Engine::Cranelift)
    }
    /// Bind a machine-code Handler entrypoint to the exact pinned image.
    ///
    /// # Safety
    /// The caller must resolve `entry` from the authenticated CodeImage
    /// with the exact generated frame/step ABI. A mismatched function
    /// pointer may cause undefined behavior; an Arc alone cannot verify it.
    pub unsafe fn spawn_native(
        vm:&Vm,mailbox_capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,
        max_steps:usize,entry:NativeEntrypoint,
    )->Result<Self,VmActorBridgeError>{
        Self::start(vm,mailbox_capacity,plan,image,initial,max_steps,
            Engine::Native(entry))
    }
    fn start(
        vm:&Vm,mailbox_capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,
        max_steps:usize,engine:Engine,
    )->Result<Self,VmActorBridgeError>{
        if max_steps==0{return Err(VmActorBridgeError::InvalidBudget);}
        let store=Arc::new(ActorStore::new_pinned(
            &plan,&initial,0,Arc::clone(&image)
        ).map_err(VmActorBridgeError::Invalid)?);
        let handler_store=Arc::clone(&store);
        let actor=vm.spawn(mailbox_capacity,
            move|call:VmActorCall,_context:&ActorContext|{
                // No ActorStore mutex is held during guest execution.
                let result=match engine{
                    Engine::Cranelift=>execute_compiled(
                        &handler_store,&plan,Arc::clone(&image),
                        &call,max_steps,
                    ),
                    Engine::Native(entry)=>execute_native(
                        &handler_store,&plan,Arc::clone(&image),
                        &call,max_steps,entry,
                    ),
                };
                // Reply delivery is nonblocking even when the receiver
                // disconnected. No scheduler lock is held here.
                let _=call.reply.send(result);
                ActorDecision::Continue
            }
        ).map_err(VmActorBridgeError::Runtime)?;
        Ok(Self{actor,store})
    }
    pub fn actor(&self)->&ActorRef<VmActorCall>{&self.actor}
    pub fn store(&self)->&Arc<ActorStore>{&self.store}
    /// Returns the owned rejected message if the VM mailbox is full,
    /// paused, closing or stopped. No user-visible request is silently
    /// dropped and no synchronous waiting takes place in this API.
    pub fn try_call(
        &self,handler_id:u32,arguments:Vec<Value>
    )->Result<mpsc::Receiver<Result<WireValue,Fault>>,SendError<VmActorCall>>{
        let (reply,rx)=mpsc::channel();
        self.actor.try_send(VmActorCall::new(handler_id,arguments,reply))?;
        Ok(rx)
    }
}
fn execute_compiled(
    store:&ActorStore,plan:&ActorPlan,image:Arc<CodeImage>,
    call:&VmActorCall,max_steps:usize,
)->Result<WireValue,Fault>{
    let invocation=store.start(plan,image,call.handler_id,&call.arguments)?;
    if invocation.run_slice(max_steps){
        invocation.cancel();
        // Never commit a partial Actor state after exceeding the turn.
        return Err(Fault::InvalidPlan(
            "VM Actor Handler exceeded synchronous turn budget".into()
        ));
    }
    store.commit(&invocation)?.ok_or_else(||
        Fault::InvalidPlan("VM Actor Handler has no terminal result".into()))
}
fn execute_native(
    store:&ActorStore,plan:&ActorPlan,image:Arc<CodeImage>,
    call:&VmActorCall,max_steps:usize,entry:NativeEntrypoint,
)->Result<WireValue,Fault>{
    // Safety: spawn_native requires a validated pointer belonging to
    // this exact image, and it remains pinned during the whole turn.
    let invocation=unsafe{store.start_native(
        plan,image,call.handler_id,&call.arguments,entry
    )}?;
    if invocation.run_slice(max_steps){
        invocation.cancel();
        return Err(Fault::InvalidPlan(
            "native VM Actor Handler exceeded synchronous turn budget".into()
        ));
    }
    store.commit_native(&invocation)?.ok_or_else(||
        Fault::InvalidPlan("native VM Actor Handler has no terminal result".into()))
}
#[cfg(test)]
mod tests{
    use super::*;
    use std::time::Duration;
    use celc_parser::parse;
    fn fixture()->(Arc<ActorPlan>,Arc<CodeImage>){
        let program=parse(r#"
            actor Counter{
                state{count:u64=0}
                on Put(next:u64)->u64{
                    state.count=next;
                    return state.count;
                }
            }
        "#).unwrap();
        (Arc::new(ActorPlan::compile(&program,"Counter",1).unwrap()),
         Arc::new(CodeImage::new(1,[1;32],1,())))
    }
    #[test]
    fn discarded_vm_mailbox_request_reports_cancelled_once(){
        let (reply,receiver)=mpsc::channel();
        let request=VmActorCall{
            handler_id:1,arguments:vec![Value::U64(1)],
            reply:reply.into(),
        };
        drop(request);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            Err(Fault::Cancelled));
        assert!(receiver.try_recv().is_err());
    }
    #[test]
    fn completed_vm_actor_reply_does_not_emit_spurious_cancellation(){
        let (sender,receiver)=mpsc::channel();
        let reply=VmActorReply::from(sender);
        assert_eq!(reply.send(Ok(WireValue::U64(8))),Ok(()));
        assert_eq!(reply.send(Ok(WireValue::U64(9))),
            Err(mpsc::SendError(Ok(WireValue::U64(9)))));
        drop(reply);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            Ok(WireValue::U64(8)));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn vm_shutdown_reports_cancelled_to_calls_not_yet_dispatched(){
        use std::thread;
        let mut vm=Vm::new(1,1).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (release_tx,release_rx)=mpsc::channel();
        let actor=vm.spawn(4,move|call:VmActorCall,_|{
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            let _=call.reply.send(Ok(WireValue::U64(1)));
            ActorDecision::Continue
        }).unwrap();
        let (reply_first,first_rx)=mpsc::channel();
        actor.try_send(VmActorCall{
            handler_id:1,arguments:vec![],reply:reply_first.into(),
        }).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let (reply_queued,queued_rx)=mpsc::channel();
        actor.try_send(VmActorCall{
            handler_id:1,arguments:vec![],reply:reply_queued.into(),
        }).unwrap();
        let closing=thread::spawn(move||vm.shutdown());
        assert_eq!(queued_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            Err(Fault::Cancelled));
        release_tx.send(()).unwrap();
        assert_eq!(first_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            Ok(WireValue::U64(1)));
        closing.join().unwrap();
    }

    #[test]
    fn vm_mailbox_runs_typed_handler_and_atomically_commits(){
        let mut vm=Vm::new(2,4).unwrap();
        let (plan,image)=fixture();
        let bridge=VmActorBridge::spawn(&vm,8,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1024).unwrap();
        let a=bridge.try_call(1,vec![Value::U64(4)]).unwrap();
        let b=bridge.try_call(1,vec![Value::U64(8)]).unwrap();
        assert_eq!(a.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(4)));
        assert_eq!(b.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(8)));
        let (revision,state)=bridge.store().snapshot();
        assert_eq!(revision,2);
        assert_eq!(plan.contract().read_state_field(&state,1).unwrap(),
            Value::U64(8));
        vm.shutdown();
    }
    #[test]
    fn vm_rejects_invalid_handler_before_committing_any_state(){
        let mut vm=Vm::new(1,4).unwrap();
        let (plan,image)=fixture();
        let bridge=VmActorBridge::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1024).unwrap();
        let wrong=bridge.try_call(999,vec![]).unwrap();
        assert!(matches!(
            wrong.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(Fault::InvalidValue(_))
        ));
        assert_eq!(bridge.store().snapshot().0,0);
        vm.shutdown();
    }
    #[test]
    fn paused_vm_actor_rejects_calls_without_losing_request_ownership(){
        let mut vm=Vm::new(1,2).unwrap();
        let (plan,image)=fixture();
        let bridge=VmActorBridge::spawn(&vm,2,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1024).unwrap();
        let pause=bridge.actor().request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        let rejected=bridge.try_call(1,vec![Value::U64(13)]);
        let Err(SendError::Closed(call))=rejected else{
            panic!("paused Actor must reject a new VM Handler request")
        };
        assert_eq!(call.handler_id,1);
        assert_eq!(call.arguments,vec![Value::U64(13)]);
        assert_eq!(bridge.store().snapshot().0,0);
        assert!(pause.resume());
        let received=bridge.try_call(call.handler_id,call.arguments).unwrap();
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(13)));
        assert_eq!(bridge.store().snapshot().0,1);
        vm.shutdown();
    }

    #[test]
    fn vm_actor_budget_failure_does_not_publish_partial_state(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=fixture();
        let bridge=VmActorBridge::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let response=bridge.try_call(1,vec![Value::U64(42)]).unwrap();
        assert!(matches!(
            response.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(Fault::InvalidPlan(_))
        ));
        assert_eq!(bridge.store().snapshot().0,0);
        vm.shutdown();
    }
}
