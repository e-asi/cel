//! VM-owned source-level async await admission and lifecycle.
//! Reuses Vm's scheduler and WaitRegistry, never starts a worker thread.
//! A waiting task retains its exact CodeImage but consumes no worker.
//! External RPC submission remains owned by the Host effect executor.
use std::collections::HashMap;
use std::sync::{Arc,Mutex,MutexGuard,Weak};
use std::time::{Duration,Instant};
use cel_io::{OpToken,OperationTable};
use cel_code_lifetime::CodeImage;
use cel_runtime::{Vm,RuntimeError,ExternalWorkError,ActorPause};
use cel_scheduler::SchedulerHandle;
use crate::vm_actor_cooperative::CooperativeVmActor;
use cel_schema::Value;
use celc_continuation::ContinuationPlan;
use crate::async_wake::{AsyncWakeTask,AsyncWakeError,AsyncOutcome,PendingEffect};
use crate::wait_registry::{WaitRegistry,WaitError,WaitTicket,WaitStats,Wake};

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
    m.lock().unwrap_or_else(|p|p.into_inner())
}
/// Waits revoked from one paused Actor, each paired with its settlement.
type RevokedWaits=Vec<(u64,Result<AsyncOutcome,VmAsyncError>)>;
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum VmAsyncError{
    InvalidCapacity,InvalidNamespace,Closed,Full,DuplicateNamespace,UnknownNamespace,
    Registry(WaitError),Runtime(RuntimeError),Task(AsyncWakeError),
    Actor(ExternalWorkError),WrongScheduler,InvalidPause,
}
struct TaskEntry{
    task:Arc<AsyncWakeTask>,
    // Keep the Actor pause barrier closed for the entire await lifetime.
    // The guard must be released only after terminal result or VM close.
    actor_lease:Option<cel_runtime::ActorWorkGuard<crate::vm_actor_bridge::VmActorCall>>,
}
struct State{
    closed:bool,
    tasks:HashMap<u64,TaskEntry>,
    highest_namespace:u64,
}
struct Owner{
    waits:Arc<WaitRegistry>,
    scheduler:SchedulerHandle,
    capacity:usize,
    state:Mutex<State>,
}
impl Owner{
    fn close(&self)->usize{
        let tasks={
            let mut state=lock(&self.state);
            if state.closed{return 0;}
            state.closed=true;
            state.tasks.values().map(|entry|Arc::clone(&entry.task))
                .collect::<Vec<_>>()
        };
        // VM shutdown may stop Scheduler before a queued cancellation
        // slice runs. Complete waiting frames synchronously so their
        // terminal outcome and WaitTicket cleanup do not depend on
        // any later worker scheduling.
        for task in &tasks{task.abort_on_vm_shutdown();}
        self.waits.close();
        // A closed service has no executable work left. Release Actor
        // leases without discarding terminal results. Do not drop work
        // guards under the service mutex (Actor exit callbacks can run).
        let leases={
            let mut state=lock(&self.state);
            state.tasks.values_mut()
                .filter_map(|entry|entry.actor_lease.take())
                .collect::<Vec<_>>()
        };
        drop(leases);
        tasks.len()
    }
}
/// Results of a single nonblocking Host reactor sweep. Each result
/// corresponds to an OS-confirmed I/O completion; rejection is explicit
/// and never causes an unsafe replay of the completed kernel operation.
#[derive(Debug)]
pub struct ReactorPoll{
    pub completions:Vec<(OpToken,Result<Wake,WaitError>)>,
    pub expired:usize,
}
/// Namespace-scoped tasks are registered before initial scheduling.
/// VM shutdown first closes admission, then requests cancellation and
/// closes pending tickets before stopping Scheduler workers.
pub struct VmAsyncService{
    owner:Arc<Owner>,
}
impl VmAsyncService{
    pub fn attach(vm:&Vm,capacity:usize)->Result<Self,VmAsyncError>{
        if capacity==0{
            return Err(VmAsyncError::InvalidCapacity);
        }
        let scheduler=vm.scheduler_handle();
        let waits=Arc::new(WaitRegistry::new(
            scheduler.clone(),capacity
        ).map_err(VmAsyncError::Registry)?);
        let owner=Arc::new(Owner{
            waits,scheduler,capacity,state:Mutex::new(State{
                closed:false,tasks:HashMap::new(),highest_namespace:0,
            }),
        });
        let weak:Weak<Owner>=Arc::downgrade(&owner);
        vm.register_shutdown_hook(move||{
            if let Some(owner)=weak.upgrade(){owner.close();}
        }).map_err(VmAsyncError::Runtime)?;
        Ok(Self{owner})
    }
    pub fn registry(&self)->Arc<WaitRegistry>{
        Arc::clone(&self.owner.waits)
    }
    /// Drain authoritative OS completions and signal elapsed deadlines.
    /// Does not block, poll an OS descriptor, or perform I/O itself.
    /// The platform IOCP/epoll/kqueue adapter must submit and complete
    /// OperationTable operations before calling this method.
    pub fn poll_reactor(
        &self,operations:&OperationTable,now:Instant,max:usize
    )->ReactorPoll{
        let limit=max;
        ReactorPoll{
            completions:self.owner.waits.drain_confirmed_io(operations,limit),
            expired:self.owner.waits.expire_due(now,limit),
        }
    }
    /// Complete an owned source-level effect using its exact ticket
    /// and namespace. On backpressure the same bytes are returned for
    /// journaling/retry; never reissue the external provider operation.
    pub fn try_complete_effect(
        &self,effect:&PendingEffect,bytes:Vec<u8>,
    )->Result<Wake,(WaitError,Vec<u8>)>{
        let namespace=(effect.correlation_id>>64) as u64;
        let registered=lock(&self.owner.state).tasks.get(&namespace)
            .is_some_and(|entry|entry.task.current_ticket()==Some(effect.ticket));
        if !registered{
            return Err((WaitError::UnknownTicket,bytes));
        }
        self.owner.waits.try_complete_rpc_ticket_owned(
            effect.ticket,effect.correlation_id,bytes
        )
    }
    pub fn stats(&self)->WaitStats{self.owner.waits.stats()}
    pub fn active(&self)->usize{lock(&self.owner.state).tasks.len()}
    pub fn is_closed(&self)->bool{lock(&self.owner.state).closed}
    /// Monotonically increasing namespace admission. O(1) anti-ABA:
    /// the Host never reuses an old correlation namespace, even after
    /// the corresponding task is reaped, without accumulating an
    /// unbounded historical HashSet in a long-lived VM.
    pub fn start(
        &self,code:Arc<CodeImage>,plan:Arc<ContinuationPlan>,
        instance:u32,parameters:Vec<Value>,namespace:u64,
        timeout:Duration,
    )->Result<Arc<AsyncWakeTask>,VmAsyncError>{
        if namespace==0{return Err(VmAsyncError::InvalidNamespace);}
        let mut state=lock(&self.owner.state);
        if state.closed{return Err(VmAsyncError::Closed);}
        if namespace!=0 && namespace<=state.highest_namespace{
            return Err(VmAsyncError::DuplicateNamespace);
        }
        if state.tasks.len()>=self.owner.capacity{
            return Err(VmAsyncError::Full);
        }
        let task=AsyncWakeTask::new(
            &self.owner.waits,code,plan,instance,parameters,
            namespace,timeout
        ).map_err(VmAsyncError::Task)?;
        // Publish the exact task before Scheduler can run its first
        // slice. Shutdown must not miss a newly admitted task.
        state.tasks.insert(namespace,TaskEntry{
            task:Arc::clone(&task),actor_lease:None,
        });
        state.highest_namespace=namespace;
        if let Err(error)=task.start(){
            let removed=state.tasks.remove(&namespace);
            drop(state);
            drop(removed);
            return Err(VmAsyncError::Task(error));
        }
        Ok(task)
    }
    /// Start a source-level await that belongs to a cooperative Actor.
    /// An external-work guard prevents the Actor from reaching a hot
    /// update safepoint while the original Frame is suspended.
    ///
    /// Admission obtains the lease FIRST, then captures the exact
    /// CodeImage; a concurrent pause cannot switch code between those
    /// two operations. The caller must not pass a separately constructed
    /// or unsigned CodeImage.
    pub fn start_for_actor(
        &self,actor:&CooperativeVmActor,plan:Arc<ContinuationPlan>,
        instance:u32,parameters:Vec<Value>,namespace:u64,
        timeout:Duration,
    )->Result<Arc<AsyncWakeTask>,VmAsyncError>{
        let lease=actor.actor().try_begin_external_work()
            .map_err(VmAsyncError::Actor)?;
        if !actor.uses_scheduler(&self.owner.scheduler){
            return Err(VmAsyncError::WrongScheduler);
        }
        let code=actor.current_code_image();
        if namespace==0{return Err(VmAsyncError::InvalidNamespace);}
        let mut state=lock(&self.owner.state);
        if state.closed{return Err(VmAsyncError::Closed);}
        if namespace!=0 && namespace<=state.highest_namespace{
            return Err(VmAsyncError::DuplicateNamespace);
        }
        if state.tasks.len()>=self.owner.capacity{
            return Err(VmAsyncError::Full);
        }
        let task=AsyncWakeTask::new(
            &self.owner.waits,code,plan,instance,parameters,
            namespace,timeout
        ).map_err(VmAsyncError::Task)?;
        state.tasks.insert(namespace,TaskEntry{
            task:Arc::clone(&task),actor_lease:Some(lease),
        });
        state.highest_namespace=namespace;
        if let Err(error)=task.start(){
            let removed=state.tasks.remove(&namespace);
            drop(state);
            drop(removed); // release Actor work after unlocking state
            return Err(VmAsyncError::Task(error));
        }
        Ok(task)
    }
    pub fn take_effect(&self,namespace:u64)->Option<PendingEffect>{
        let task=lock(&self.owner.state).tasks.get(&namespace)
            .map(|entry|Arc::clone(&entry.task));
        task.and_then(|task|task.take_effect())
    }
    pub fn cancel(&self,namespace:u64)->Result<(),VmAsyncError>{
        let task=lock(&self.owner.state).tasks.get(&namespace)
            .map(|entry|Arc::clone(&entry.task))
            .ok_or(VmAsyncError::UnknownNamespace)?;
        task.cancel();
        Ok(())
    }
    /// Explicitly revoke one outstanding source await and collect its
    /// terminal outcome. Unlike best-effort cancel(), this waits for a
    /// currently executing Frame slice to exit, then synchronously
    /// detaches its WaitTicket before releasing the ActorWorkGuard.
    ///
    /// This is useful for planned Actor hot upgrades: after this call
    /// succeeds, the lease held by THIS async task no longer obstructs
    /// the pause barrier. Other async tasks / mailbox turns may still
    /// hold separate leases.
    ///
    /// IMPORTANT: the Host must reconcile any already submitted
    /// external effect by its original correlation ID. Revocation
    /// NEVER reverses side effects that reached the external service.
    pub fn revoke_and_reap(
        &self,namespace:u64
    )->Result<AsyncOutcome,VmAsyncError>{
        let task={
            let state=lock(&self.owner.state);
            state.tasks.get(&namespace).map(|entry|Arc::clone(&entry.task))
                .ok_or(VmAsyncError::UnknownNamespace)?
        };
        // Do not hold the service mutex while waiting for a running
        // continuation slice. The task state mutex serializes terminal
        // publication with Scheduler::run.
        task.abort_on_vm_shutdown();
        let removed={
            let mut state=lock(&self.owner.state);
            state.tasks.remove(&namespace)
                .ok_or(VmAsyncError::UnknownNamespace)?
        };
        let outcome=removed.task.take_result().ok_or(
            VmAsyncError::Task(AsyncWakeError::Cancelled)
        )?;
        drop(removed); // Actor exit hooks run outside the service mutex.
        Ok(outcome)
    }
    /// Revoke async tasks held by exactly one paused cooperative Actor.
    /// The ActorPause token MUST belong to that mailbox. Once a pause
    /// is requested, try_begin_external_work cannot admit new bound
    /// tasks, so this snapshot covers all its currently registered
    /// source-level awaits. Other Actors and standalone tasks are left
    /// untouched.
    ///
    /// Results are individually retained, including any unexpected
    /// admission/removal conflict. Do not silently discard outcomes
    /// when planning a hot upgrade.
    pub fn revoke_paused_actor_waits(
        &self,actor:&CooperativeVmActor,
        pause:&ActorPause<crate::vm_actor_bridge::VmActorCall>,
    )->Result<RevokedWaits,VmAsyncError>{
        if !pause.belongs_to(actor.actor()){
            return Err(VmAsyncError::InvalidPause);
        }
        if !actor.uses_scheduler(&self.owner.scheduler){
            return Err(VmAsyncError::WrongScheduler);
        }
        let actor_id=actor.actor().id();
        let mut namespaces={
            let state=lock(&self.owner.state);
            state.tasks.iter().filter_map(|(namespace,entry)|{
                entry.actor_lease.as_ref()
                    .filter(|lease|lease.actor_id()==actor_id)
                    .map(|_|*namespace)
            }).collect::<Vec<_>>()
        };
        namespaces.sort_unstable();
        Ok(namespaces.into_iter().map(|namespace|{
            (namespace,self.revoke_and_reap(namespace))
        }).collect())
    }
    /// Reap only a terminal task; never remove a suspended Frame,
    /// since it owns the CodeImage/WaitTicket lifecycle.
    pub fn take_finished(&self,namespace:u64)->Option<AsyncOutcome>{
        let task={
            let mut state=lock(&self.owner.state);
            let task=state.tasks.get(&namespace)?;
            if !task.task.is_finished(){return None;}
            state.tasks.remove(&namespace)?
        };
        let outcome=task.task.take_result();
        // Drop the ActorWorkGuard OUTSIDE the service state lock:
        // releasing a guard may publish Actor exit notifications.
        drop(task);
        outcome
    }
    pub fn finish_ticket(&self,namespace:u64)->Option<WaitTicket>{
        lock(&self.owner.state).tasks.get(&namespace)
            .and_then(|entry|entry.task.current_ticket())
    }
    /// Closing the service requests cancellation but never claims that
    /// an already submitted external RPC has been rolled back.
    pub fn close(&self)->usize{self.owner.close()}
}
impl Drop for VmAsyncService{
    fn drop(&mut self){self.owner.close();}
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::time::{Instant,Duration};
    use cel_runtime::Vm;
    use celc_parser::{parse,Item};
    use celc_continuation::lower;
    use cel_schema::{encode,decode};
    fn plan()->Arc<ContinuationPlan>{
        let program=parse(
            "async query():i64 -> n:i64=await fetch(),return n+1."
        ).unwrap();
        let Item::Function(function)=&program.items[0] else{panic!();};
        Arc::new(lower(function).unwrap())
    }
    fn code()->Arc<CodeImage>{
        Arc::new(CodeImage::new(1,[1;32],1,()))
    }
    fn until(mut predicate:impl FnMut()->bool){
        let deadline=Instant::now()+Duration::from_secs(5);
        while !predicate(){
            assert!(Instant::now()<deadline,"async service timeout");
            std::thread::yield_now();
        }
    }
    #[test]
    fn vm_owned_await_releases_worker_and_wakes_exact_frame(){
        let mut vm=Vm::new(1,2).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        let task=service.start(code(),plan(),1,vec![],9,
            Duration::from_secs(30)).unwrap();
        assert!(matches!(service.start(code(),plan(),1,vec![],9,
            Duration::from_secs(30)),Err(VmAsyncError::DuplicateNamespace)));
        until(||task.is_waiting());
        let effect=service.take_effect(9).unwrap();
        assert_eq!(effect.correlation_id>>64,9);
        assert_eq!(service.try_complete_effect(
            &effect,encode(&Value::I64(41)).unwrap()
        ),Ok(crate::wait_registry::Wake::Scheduled));
        until(||task.is_finished());
        let AsyncOutcome::Complete(result)=service.take_finished(9).unwrap()
            else{panic!("expected completed source await");};
        assert_eq!(decode(&result).unwrap(),Value::I64(42));
        assert_eq!(service.active(),0);
        assert!(matches!(service.start(code(),plan(),1,vec![],9,
            Duration::from_secs(30)),Err(VmAsyncError::DuplicateNamespace)));
        assert!(matches!(service.start(code(),plan(),1,vec![],8,
            Duration::from_secs(30)),Err(VmAsyncError::DuplicateNamespace)));
        vm.shutdown();
    }
    #[test]
    fn reactor_deadline_sweep_resumes_exact_awaiting_source_frame(){
        let mut vm=Vm::new(1,2).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        let task=service.start(code(),plan(),1,vec![],33,
            Duration::from_millis(1)).unwrap();
        until(||task.is_waiting()||task.is_finished());
        let operations=OperationTable::new(4);
        let swept=service.poll_reactor(
            &operations,Instant::now()+Duration::from_secs(2),4
        );
        assert!(swept.completions.is_empty());
        assert!(swept.expired<=1);
        until(||task.is_finished());
        assert!(matches!(service.take_finished(33),
            Some(AsyncOutcome::Failed(AsyncWakeError::Deadline))));
        assert_eq!(service.stats().registered,0);
        vm.shutdown();
    }
    #[test]
    fn wrong_effect_ticket_never_consumes_another_frame_reply(){
        let mut vm=Vm::new(1,2).unwrap();
        let service=VmAsyncService::attach(&vm,3).unwrap();
        let first=service.start(code(),plan(),1,vec![],41,
            Duration::from_secs(10)).unwrap();
        let second=service.start(code(),plan(),2,vec![],42,
            Duration::from_secs(10)).unwrap();
        until(||first.is_waiting()&&second.is_waiting());
        let first_effect=service.take_effect(41).unwrap();
        let second_effect=service.take_effect(42).unwrap();
        let payload=encode(&Value::I64(19)).unwrap();
        let mut forged=first_effect;
        forged.ticket=second_effect.ticket;
        assert_eq!(service.try_complete_effect(&forged,payload.clone()),
            Err((WaitError::UnknownTicket,payload.clone())));
        // Deliver to the real source; the other task is unaffected.
        assert_eq!(service.try_complete_effect(
            &second_effect,payload
        ),Ok(Wake::Scheduled));
        until(||second.is_finished());
        assert!(matches!(service.take_finished(42),
            Some(AsyncOutcome::Complete(_))));
        assert!(!first.is_finished());
        service.cancel(41).unwrap();
        vm.shutdown();
    }
    #[test]
    fn paused_actor_revokes_old_await_then_installs_v2_handler_in_place(){
        use crate::actor::ActorPlan;
        use crate::vm_actor_cooperative::CooperativeVmActor;
        use celc_mir::sum_layout::Value as MirValue;
        let old=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,return state.count
            .
        }"#).unwrap();
        let upgraded=parse(r#"actor Counter{
            state{count:u64=0, previous:u64=99}
            Put(next:u64):u64 ->
                state.previous=state.count,
                state.count=next,
                return state.previous
            .
        }"#).unwrap();
        let old_plan=Arc::new(ActorPlan::compile(
            &old,"Counter",1
        ).unwrap());
        let new_plan=Arc::new(ActorPlan::compile(
            &upgraded,"Counter",2
        ).unwrap());
        let mut vm=Vm::new(2,2).unwrap();
        let image=code();
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old_plan),Arc::clone(&image),
            old_plan.contract().state_initial.clone(),1
        ).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        let waiting=service.start_for_actor(
            &actor,plan(),1,vec![],120,Duration::from_secs(30)
        ).unwrap();
        until(||waiting.is_waiting());
        let pause=actor.actor().request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        let cancelled=service.revoke_paused_actor_waits(&actor,&pause)
            .unwrap();
        assert_eq!(cancelled,vec![(
            120,Ok(AsyncOutcome::Failed(AsyncWakeError::Cancelled))
        )]);
        until(||pause.is_quiescent());
        let (revision,_)=actor.upgrade_mir_paused(
            &pause,Arc::clone(&new_plan),
            Arc::new(CodeImage::new(2,[2;32],2,()))
        ).unwrap();
        assert_eq!(revision,1);
        assert_eq!(actor.current_code_image().version,2);
        assert!(pause.resume());
        let reply=actor.try_call(1,vec![MirValue::U64(27)]).unwrap();
        assert_eq!(reply.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(Value::U64(0)));
        assert_eq!(actor.store().snapshot().0,2);
        vm.shutdown();
    }
    #[test]
    fn paused_actor_bulk_revoke_does_not_cancel_other_actor_waits(){
        use crate::actor::ActorPlan;
        use crate::vm_actor_cooperative::CooperativeVmActor;
        let ast=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,return state.count
            .
        }"#).unwrap();
        let typed=Arc::new(ActorPlan::compile(
            &ast,"Counter",1
        ).unwrap());
        let mut vm=Vm::new(2,2).unwrap();
        let one=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&typed),code(),
            typed.contract().state_initial.clone(),1
        ).unwrap();
        let two=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&typed),code(),
            typed.contract().state_initial.clone(),1
        ).unwrap();
        let service=VmAsyncService::attach(&vm,4).unwrap();
        let a=service.start_for_actor(&one,plan(),1,vec![],110,
            Duration::from_secs(30)).unwrap();
        let b=service.start_for_actor(&two,plan(),1,vec![],111,
            Duration::from_secs(30)).unwrap();
        until(||a.is_waiting()&&b.is_waiting());
        let wrong=two.actor().request_pause_after_drain().unwrap();
        assert!(matches!(
            service.revoke_paused_actor_waits(&one,&wrong),
            Err(VmAsyncError::InvalidPause)
        ));
        let pause=one.actor().request_pause_after_drain().unwrap();
        let revoked=service.revoke_paused_actor_waits(&one,&pause).unwrap();
        assert_eq!(revoked,vec![(
            110,Ok(AsyncOutcome::Failed(AsyncWakeError::Cancelled))
        )]);
        assert_eq!(service.active(),1);
        assert_eq!(service.stats().registered,1);
        assert!(b.is_waiting());
        until(||pause.is_quiescent());
        assert!(pause.resume());
        assert!(wrong.resume());
        service.revoke_and_reap(111).unwrap();
        vm.shutdown();
    }
    #[test]
    fn targeted_revoke_releases_only_selected_actor_await_lease(){
        use crate::actor::ActorPlan;
        use crate::vm_actor_cooperative::CooperativeVmActor;
        let source=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,return state.count
            .
        }"#).unwrap();
        let plan_actor=Arc::new(ActorPlan::compile(
            &source,"Counter",1
        ).unwrap());
        let mut vm=Vm::new(2,2).unwrap();
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&plan_actor),code(),
            plan_actor.contract().state_initial.clone(),1
        ).unwrap();
        let service=VmAsyncService::attach(&vm,4).unwrap();
        let left=service.start_for_actor(&actor,plan(),1,vec![],101,
            Duration::from_secs(30)).unwrap();
        let right=service.start_for_actor(&actor,plan(),2,vec![],102,
            Duration::from_secs(30)).unwrap();
        until(||left.is_waiting()&&right.is_waiting());
        let pause=actor.actor().request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        assert_eq!(service.revoke_and_reap(101),
            Ok(AsyncOutcome::Failed(AsyncWakeError::Cancelled)));
        assert_eq!(service.active(),1);
        assert!(!pause.is_quiescent(),
            "second awaiting task must still block Actor upgrade");
        assert_eq!(service.stats().registered,1);
        assert_eq!(service.revoke_and_reap(102),
            Ok(AsyncOutcome::Failed(AsyncWakeError::Cancelled)));
        assert_eq!(service.stats().registered,0);
        until(||pause.is_quiescent());
        assert!(pause.resume());
        vm.shutdown();
    }
    #[test]
    fn revoke_prevents_late_provider_reply_after_work_lease_release(){
        let mut vm=Vm::new(1,2).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        let task=service.start(code(),plan(),1,vec![],103,
            Duration::from_secs(30)).unwrap();
        until(||task.is_waiting());
        let effect=service.take_effect(103).unwrap();
        assert!(effect.begin_submission(&service.registry()));
        assert_eq!(service.revoke_and_reap(103),
            Ok(AsyncOutcome::Failed(AsyncWakeError::Cancelled)));
        let payload=encode(&Value::I64(12)).unwrap();
        assert_eq!(service.try_complete_effect(&effect,payload.clone()),
            Err((WaitError::UnknownTicket,payload)));
        assert!(matches!(service.revoke_and_reap(103),
            Err(VmAsyncError::UnknownNamespace)));
        vm.shutdown();
    }
    #[test]
    fn actor_scoped_await_prevents_hot_update_until_result_reaped(){
        use crate::actor::ActorPlan;
        use crate::vm_actor_cooperative::CooperativeVmActor;
        let source=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,return state.count
            .
        }"#).unwrap();
        let actor_plan=Arc::new(ActorPlan::compile(
            &source,"Counter",1
        ).unwrap());
        let mut vm=Vm::new(2,2).unwrap();
        let image=code();
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&actor_plan),Arc::clone(&image),
            actor_plan.contract().state_initial.clone(),1,
        ).unwrap();
        let service=VmAsyncService::attach(&vm,4).unwrap();
        let task=service.start_for_actor(
            &actor,plan(),1,vec![],91,Duration::from_secs(30)
        ).unwrap();
        assert!(Arc::ptr_eq(&task.code_image(),&image));
        until(||task.is_waiting());
        let pause=actor.actor().request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent(),
            "suspended source await must retain ActorWorkGuard");
        let pending=service.take_effect(91).unwrap();
        assert_eq!(service.try_complete_effect(
            &pending,encode(&Value::I64(5)).unwrap()
        ),Ok(Wake::Scheduled));
        until(||task.is_finished());
        // Terminal task still owns its lease until the Host reaps it.
        assert!(!pause.is_quiescent());
        let AsyncOutcome::Complete(bytes)=service.take_finished(91).unwrap()
            else{panic!("expected terminal source await");};
        assert_eq!(decode(&bytes).unwrap(),Value::I64(6));
        until(||pause.is_quiescent());
        assert!(pause.resume());
        vm.shutdown();
    }
    #[test]
    fn zero_namespace_is_rejected_before_registering_an_actor_lease(){
        use crate::actor::ActorPlan;
        use crate::vm_actor_cooperative::CooperativeVmActor;
        let ast=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,return state.count
            .
        }"#).unwrap();
        let plan_actor=Arc::new(ActorPlan::compile(
            &ast,"Counter",1
        ).unwrap());
        let mut vm=Vm::new(1,2).unwrap();
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&plan_actor),code(),
            plan_actor.contract().state_initial.clone(),1
        ).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        assert!(matches!(
            service.start_for_actor(
                &actor,plan(),1,vec![],0,Duration::from_secs(30)
            ),Err(VmAsyncError::InvalidNamespace)
        ));
        assert!(matches!(
            service.start(code(),plan(),1,vec![],0,
                Duration::from_secs(30)
            ),Err(VmAsyncError::InvalidNamespace)
        ));
        assert_eq!(actor.actor().status().external_work,0);
        assert_eq!(service.active(),0);
        vm.shutdown();
    }
    #[test]
    fn actor_async_rejects_cross_vm_scheduler_before_task_registration(){
        use crate::actor::ActorPlan;
        use crate::vm_actor_cooperative::CooperativeVmActor;
        let ast=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,return state.count
            .
        }"#).unwrap();
        let plan_actor=Arc::new(ActorPlan::compile(
            &ast,"Counter",1
        ).unwrap());
        let mut first_vm=Vm::new(1,2).unwrap();
        let mut second_vm=Vm::new(1,2).unwrap();
        let actor=CooperativeVmActor::spawn(
            &second_vm,4,Arc::clone(&plan_actor),code(),
            plan_actor.contract().state_initial.clone(),1
        ).unwrap();
        let service=VmAsyncService::attach(&first_vm,2).unwrap();
        assert!(matches!(
            service.start_for_actor(
                &actor,plan(),1,vec![],77,Duration::from_secs(30)
            ),Err(VmAsyncError::WrongScheduler)
        ));
        assert_eq!(service.active(),0);
        assert_eq!(actor.actor().status().external_work,0);
        first_vm.shutdown();
        second_vm.shutdown();
    }
    #[test]
    fn closing_service_releases_actor_await_lease_and_keeps_cancelled_result(){
        use crate::actor::ActorPlan;
        use crate::vm_actor_cooperative::CooperativeVmActor;
        let source=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,return state.count
            .
        }"#).unwrap();
        let plan_actor=Arc::new(ActorPlan::compile(
            &source,"Counter",1
        ).unwrap());
        let mut vm=Vm::new(1,2).unwrap();
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&plan_actor),code(),
            plan_actor.contract().state_initial.clone(),1
        ).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        let task=service.start_for_actor(
            &actor,plan(),1,vec![],92,Duration::from_secs(30)
        ).unwrap();
        until(||task.is_waiting());
        let pause=actor.actor().request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        assert_eq!(service.close(),1);
        until(||pause.is_quiescent());
        assert_eq!(service.take_finished(92),
            Some(AsyncOutcome::Failed(AsyncWakeError::Cancelled)));
        assert!(pause.resume());
        vm.shutdown();
    }
    #[test]
    fn vm_shutdown_cancels_waiting_frames_and_seals_new_admission(){
        let mut vm=Vm::new(1,2).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        let task=service.start(code(),plan(),1,vec![],10,
            Duration::from_secs(30)).unwrap();
        until(||task.is_waiting());
        vm.shutdown();
        assert!(service.is_closed());
        assert!(matches!(service.start(code(),plan(),1,vec![],11,
            Duration::from_secs(30)),Err(VmAsyncError::Closed)));
        assert!(task.is_finished());
        assert_eq!(task.current_ticket(),None);
        assert_eq!(service.take_finished(10),
            Some(AsyncOutcome::Failed(AsyncWakeError::Cancelled)));
        assert_eq!(service.stats().registered,0);
        assert!(service.stats().closed);
    }
    #[test]
    fn vm_shutdown_rejects_late_rpc_even_if_effect_was_claimed(){
        let mut vm=Vm::new(1,2).unwrap();
        let service=VmAsyncService::attach(&vm,2).unwrap();
        let task=service.start(code(),plan(),1,vec![],70,
            Duration::from_secs(30)).unwrap();
        until(||task.is_waiting());
        let effect=service.take_effect(70).unwrap();
        assert!(effect.begin_submission(&service.registry()));
        // The external side effect may have already happened; shutdown
        // must not accept its late completion into an obsolete frame.
        vm.shutdown();
        assert_eq!(service.try_complete_effect(&effect,
            encode(&Value::I64(5)).unwrap()
        ),Err((WaitError::UnknownTicket,
            encode(&Value::I64(5)).unwrap())));
        assert_eq!(service.take_finished(70),
            Some(AsyncOutcome::Failed(AsyncWakeError::Cancelled)));
        assert_eq!(service.stats().registered,0);
    }

    #[test]
    fn close_prevents_new_task_and_repeated_close_is_idempotent(){
        let mut vm=Vm::new(1,2).unwrap();
        let service=VmAsyncService::attach(&vm,1).unwrap();
        assert_eq!(service.close(),0);
        assert_eq!(service.close(),0);
        assert!(matches!(service.start(code(),plan(),1,vec![],5,
            Duration::from_secs(1)),Err(VmAsyncError::Closed)));
        vm.shutdown();
    }
}
