//! Cooperative VM Actor execution: mailbox admission is separate from
//! resumable MIR/native Handler work. A single scheduler token advances
//! one Handler quantum at a time without blocking the Actor mailbox.
//! State publication remains ordered and atomic per ActorStore revision.
//! No durable checkpointing or process crash recovery is involved.
use std::collections::{BTreeMap,VecDeque};
use std::sync::{Arc,Mutex,MutexGuard,Weak,mpsc};
use std::sync::atomic::{AtomicBool,AtomicUsize,Ordering};
use cel_code_lifetime::CodeImage;
use cel_loader::NativeCode;
use cel_runtime::{ActorContext,ActorDecision,ActorPause,ActorRef,ActorWorkGuard,SendError,Vm};
use cel_scheduler::{Runnable,SchedulerHandle};
use cel_schema::Value as WireValue;
use celc_mir::sum_layout::Value;
use crate::Fault;
use crate::actor::{ActorInvocation,ActorPlan,ActorStore,NativeActorInvocation,NativeHandlerDescriptor};
use crate::native::NativeEntrypoint;
use crate::vm_actor_bridge::{VmActorCall,VmActorBridgeError};

#[derive(Clone)]
enum Mode{Mir,Native{entries:Arc<BTreeMap<u32,NativeEntrypoint>>}}
impl Mode{
    fn native(handler_id:u32,entry:NativeEntrypoint)->Self{
        Self::Native{entries:Arc::new(BTreeMap::from([(handler_id,entry)]))}
    }
}
struct Queued{
    call:VmActorCall,
    // Hold a VM external-work lease through all subsequent yield slices.
    // A CodeImage upgrade cannot pass the Actor pause barrier prematurely.
    _lease:ActorWorkGuard<VmActorCall>,
}
enum Invocation{
    Mir(ActorInvocation),
    Native(NativeActorInvocation),
}
impl Invocation{
    fn slice(&self,quantum:usize)->bool{
        match self{
            Self::Mir(i)=>i.run_slice(quantum),
            Self::Native(i)=>i.run_slice(quantum),
        }
    }
    fn commit(self,store:&ActorStore)->Result<WireValue,Fault>{
        let done=match self{
            Self::Mir(i)=>store.commit(&i)?,
            Self::Native(i)=>store.commit_native(&i)?,
        };
        done.ok_or_else(||Fault::InvalidPlan(
            "VM Actor continuation ended without a terminal result".into()
        ))
    }
}
struct Active{invocation:Invocation,queued:Queued}
struct Inner{
    queue:VecDeque<Queued>,
    current:Option<Active>,
    scheduled:bool,
    inflight:usize,
    frozen:bool,
}
struct CodeBinding{
    plan:Arc<ActorPlan>,
    image:Arc<CodeImage>,
    mode:Mode,
}
/// Pre-migration snapshot for an exact, revision-fenced reverse cutover.
/// Never expose this as an unrestricted ActorStore downgrade.
pub(crate) struct BindingRollbackReceipt{
    previous_plan:Arc<ActorPlan>,
    previous_image:Arc<CodeImage>,
    previous_state:WireValue,
    previous_revision:u64,
    previous_mode:Mode,
    installed_image:Arc<CodeImage>,
    installed_revision:u64,
}
impl BindingRollbackReceipt{
    pub(crate) fn mark_installed(
        &mut self,image:Arc<CodeImage>,revision:u64
    ){
        self.installed_image=image;
        self.installed_revision=revision;
    }
    pub(crate) fn stage_migration(&self,next:&ActorPlan,budget:&mut crate::eval::Options)->Result<WireValue,Fault>{
        use celc_parser::Item;
        let previous=self.previous_plan.source.as_ref().ok_or_else(||Fault::InvalidPlan("code_change needs the running native Actor source types".into()))?;
        let source=next.source.as_ref().ok_or_else(||Fault::InvalidPlan("code_change needs the signed target Actor source".into()))?;
        let actor=source.items.iter().find_map(|item|match item{
            Item::Actor(actor) if actor.name==next.actor_name=>Some(actor),_=>None,
        }).ok_or_else(||Fault::InvalidPlan("signed target Actor source is missing".into()))?;
        let old=self.previous_plan.contract();
        let new=next.contract();
        let migration=crate::state_migration::Migration::prepare_sources(&next.actor_name,old,new,previous,source,&actor.upgrades)?;
        migration.apply(old,new,&self.previous_state,budget)
    }
}
struct Driver{
    scheduler:SchedulerHandle,
    code:Mutex<CodeBinding>,
    store:Arc<ActorStore>,
    quantum:usize,
    native_slice_budget:AtomicUsize,
    capacity:usize,
    actor:Mutex<Weak<ActorRef<VmActorCall>>>,
    inner:Mutex<Inner>,
    slices:AtomicUsize,
    closing:AtomicBool,
}
fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{
    mutex.lock().unwrap_or_else(|p|p.into_inner())
}
impl Driver{
    fn fail(call:VmActorCall,reason:&str){
        let _=call.reply.send(Err(Fault::InvalidPlan(reason.into())));
    }
    fn accept(self:&Arc<Self>,call:VmActorCall){
        let actor=lock(&self.actor).upgrade();
        let Some(actor)=actor else{
            Self::fail(call,"VM Actor has no active mailbox");
            return;
        };
        let lease=match actor.try_begin_admitted_work(){
            Ok(lease)=>lease,
            Err(_)=>{
                Self::fail(call,"VM Actor is paused, closed, or stopped");
                return;
            }
        };
        let mut inner=lock(&self.inner);
        if self.closing.load(Ordering::Acquire){
            drop(inner);
            let _=call.reply.send(Err(Fault::Cancelled));
            return;
        }
        if inner.inflight>=self.capacity{
            drop(inner);
            Self::fail(call,"VM Actor continuation admission is full");
            return;
        }
        inner.queue.push_back(Queued{call,_lease:lease});
        inner.inflight+=1;
        if !inner.scheduled&&!inner.frozen{
            inner.scheduled=true;
            if !self.scheduler.enqueue(Arc::clone(self) as Arc<dyn Runnable>){
                inner.scheduled=false;
                let rejected=inner.queue.drain(..).collect::<Vec<_>>();
                inner.inflight=0;
                drop(inner);
                for queued in rejected{
                    let Queued{call,_lease}=queued;
                    Self::fail(call,"VM scheduler has stopped");
                    drop(_lease);
                }
            }
        }
    }
    #[allow(clippy::result_large_err)]
    fn prepare(&self,queued:Queued)->Result<Active,(Queued,Fault)>{
        let code=lock(&self.code);
        let invocation=match &code.mode{
            Mode::Mir=>self.store.start(
                &code.plan,Arc::clone(&code.image),
                queued.call.handler_id,&queued.call.arguments,
            ).map(Invocation::Mir),
            Mode::Native{entries}=>{
                let handler_id=queued.call.handler_id;
                let Some(&entry)=entries.get(&handler_id) else{
                    return Err((queued,Fault::InvalidValue(
                        "native VM Actor entrypoint does not match Handler ID".into()
                    )));
                };
                // Safety: the caller of spawn_native must supply an
                // authenticated function for this Handler and exact ABI.
                unsafe{self.store.start_native(
                    &code.plan,Arc::clone(&code.image),
                    handler_id,&queued.call.arguments,entry,
                )}.map(Invocation::Native)
            }
        };
        match invocation{
            Ok(invocation)=>Ok(Active{invocation,queued}),
            Err(fault)=>Err((queued,fault)),
        }
    }
    /// Explicit VM lifecycle close: withdraw work that has not started.
    /// The current in-flight Handler may finish its already-started turn,
    /// matching the VM Actor close contract.
    fn cancel_queued(&self)->usize{
        self.closing.store(true,Ordering::Release);
        let (pending,parked)={
            let mut state=lock(&self.inner);
            let pending=state.queue.drain(..).collect::<Vec<_>>();
            let parked=state.current.take();
            state.inflight-=pending.len()+usize::from(parked.is_some());
            (pending,parked)
        };
        let count=pending.len()+usize::from(parked.is_some());
        for queued in pending{
            let Queued{call,_lease}=queued;
            let _=call.reply.send(Err(Fault::Cancelled));
            drop(_lease);
        }
        if let Some(Active{invocation,queued})=parked{
            let Queued{call,_lease}=queued;
            let _=call.reply.send(Err(Fault::Cancelled));
            drop(invocation);
            drop(_lease);
        }
        count
    }
    fn finish_slot(&self){
        let mut state=lock(&self.inner);
        debug_assert!(state.inflight>0);
        state.inflight-=1;
    }
}
impl Runnable for Driver{
    fn run(&self,budget:usize)->bool{
        // Exactly one scheduler token exists for the driver. A queued
        // message cannot overtake a running, yielded invocation.
        let active={
            let mut inner=lock(&self.inner);
            if let Some(active)=inner.current.take(){
                Some(active)
            }else{
                if inner.frozen{
                    inner.scheduled=false;
                    return false;
                }
                match inner.queue.pop_front(){
                    Some(queued)=>match self.prepare(queued){
                        Ok(active)=>Some(active),
                        Err((queued,error))=>{
                            drop(inner);
                            let Queued{call,_lease}=queued;
                            let _=call.reply.send(Err(error));
                            drop(_lease);
                            self.finish_slot();
                            let mut inner=lock(&self.inner);
                            if inner.queue.is_empty(){
                                inner.scheduled=false;
                                return false;
                            }
                            return true;
                        }
                    },
                    None=>{
                        inner.scheduled=false;
                        return false;
                    }
                }
            }
        };
        let Some(active)=active else{return false;};
        self.slices.fetch_add(1,Ordering::Relaxed);
        let native_budget = match &active.invocation {
            Invocation::Native(_) => self.native_slice_budget.load(Ordering::Relaxed),
            Invocation::Mir(_) => 0,
        };
        let steps = if native_budget == 0 { budget } else { native_budget };
        let quantum = self.quantum.min(steps.max(1));
        let yielded=active.invocation.slice(quantum);
        // Shutdown cancels a yielded or just-finished invocation before
        // publishing any new state. A running native call may execute its
        // current bounded slice, but cannot be rescheduled indefinitely.
        if self.closing.load(Ordering::Acquire){
            let Active{invocation,queued}=active;
            let Queued{call,_lease}=queued;
            let _=call.reply.send(Err(Fault::Cancelled));
            drop(invocation);
            drop(_lease);
            self.finish_slot();
            return false;
        }
        if yielded{
            let mut inner=lock(&self.inner);
            // Closing is also checked under the queue lock so a
            // concurrent shutdown sweep cannot miss this parked frame.
            if !self.closing.load(Ordering::Acquire){
                inner.current=Some(active);
                return true;
            }
            drop(inner);
            let Active{invocation,queued}=active;
            let Queued{call,_lease}=queued;
            let _=call.reply.send(Err(Fault::Cancelled));
            drop(invocation);
            drop(_lease);
            self.finish_slot();
            return false;
        }
        let Active{invocation,queued}=active;
        let result=invocation.commit(&self.store);
        let Queued{call,_lease}=queued;
        let _=call.reply.send(result);
        drop(_lease);
        self.finish_slot();
        let mut inner=lock(&self.inner);
        if inner.queue.is_empty()||inner.frozen{
            inner.scheduled=false;
            false
        }else{
            true
        }
    }
}
/// A bounded cooperative VM Actor with exactly one active Handler
/// continuation, FIFO message admission and fair scheduler yields.
/// Large calls no longer fail merely because one time slice ends.
pub struct CooperativeVmActor{
    actor:Arc<ActorRef<VmActorCall>>,
    driver:Arc<Driver>,
}
impl CooperativeVmActor{
    pub fn spawn(
        vm:&Vm,capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,quantum:usize,
    )->Result<Self,VmActorBridgeError>{
        Self::start(vm,capacity,plan,image,initial,quantum,Mode::Mir)
    }
    /// Resolve a compiler-generated stackless entry from the library
    /// already pinned by the supplied CodeImage, then bind it to a
    /// single Handler ID. Both MIR shape and symbol naming come from
    /// the same ActorPlan used for NativeFrame construction.
    ///
    /// # Safety
    /// The caller MUST authenticate the loaded library, its dependencies,
    /// and the signed Handler/ABI/frame-fingerprint manifest before
    /// passing the image. This interface checks symbol presence and
    /// expected name, not the actual native implementation's ABI.
    pub unsafe fn spawn_loaded_native(
        vm:&Vm,capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,
        quantum:usize,handler_id:u32,
    )->Result<Self,VmActorBridgeError>{
        let machine=plan.native_machine(handler_id)
            .map_err(VmActorBridgeError::Invalid)?;
        let library=image.resource::<NativeCode>().ok_or_else(||
            VmActorBridgeError::Invalid(Fault::InvalidPlan(
                "CodeImage does not hold a native library".into()
            ))
        )?;
        let entry=unsafe{library.resolve_stackless_entry(
            &machine.entry_symbol
        )}.map_err(|error|VmActorBridgeError::Invalid(
            Fault::InvalidPlan(format!(
                "native Actor entrypoint resolution failed: {error:?}"
            ))
        ))?;
        // Safety: the caller guarantees the exact signed native manifest;
        // the keepalive library remains pinned by the Driver's CodeImage.
        unsafe{Self::spawn_native(
            vm,capacity,plan,image,initial,quantum,handler_id,entry
        )}
    }
    /// Match authenticated release manifest metadata to the exact
    /// compiler-emitted Handler BEFORE attempting native symbol lookup.
    /// No VM Actor is admitted and no native code executes if any byte
    /// of the release/ABI/frame binding differs.
    ///
    /// # Safety
    /// The caller MUST verify the supplied descriptor came from the
    /// authenticated release and its DLL/SO is immutable with all
    /// dependencies trusted. Descriptor equality cannot attest machine
    /// code behavior, so this remains an unsafe native-code operation.
    pub unsafe fn spawn_manifest_native(
        vm:&Vm,capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,quantum:usize,
        signed:&NativeHandlerDescriptor,
    )->Result<Self,VmActorBridgeError>{
        let expected=plan.native_descriptor(signed.handler_id,&image)
            .map_err(VmActorBridgeError::Invalid)?;
        if *signed!=expected{
            return Err(VmActorBridgeError::Invalid(Fault::InvalidPlan(
                "native Actor signed descriptor differs from MIR/CodeImage".into()
            )));
        }
        // Safety: descriptor was supplied and authenticated by caller;
        // symbol lookup is still confined to this pinned CodeImage.
        unsafe{Self::spawn_loaded_native(
            vm,capacity,plan,image,initial,quantum,signed.handler_id
        )}
    }
    /// Bind every Handler in an authenticated Actor release to the same
    /// mailbox. Missing, duplicate or mismatched descriptors are rejected
    /// before an Actor is registered; every symbol must resolve first.
    ///
    /// # Safety
    /// Every descriptor must originate in the authenticated image's signed
    /// manifest. The immutable native image and all dependencies are trusted.
    pub unsafe fn spawn_manifest_native_all(
        vm:&Vm,capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,quantum:usize,
        signed:&[NativeHandlerDescriptor],
    )->Result<Self,VmActorBridgeError>{
        let entries=unsafe{Self::resolve_manifest_entries(
            &plan,&image,signed,true
        )}.map_err(VmActorBridgeError::Invalid)?;
        Self::start(vm,capacity,plan,image,initial,quantum,
            Mode::Native{entries:Arc::new(entries)})
    }
    /// Authenticate the complete requested table before resolving symbols.
    /// `complete` distinguishes the all-Handler release API from the legacy
    /// single-Handler API, which intentionally admits a restricted binding.
    unsafe fn resolve_manifest_entries(
        plan:&ActorPlan,image:&CodeImage,
        signed:&[NativeHandlerDescriptor],complete:bool,
    )->Result<BTreeMap<u32,NativeEntrypoint>,Fault>{
        if signed.is_empty() || (complete && signed.len()!=plan.contract().handlers.len()){
            return Err(Fault::InvalidPlan(
                "native Actor manifest must contain every Handler exactly once".into()
            ));
        }
        let mut descriptors=BTreeMap::new();
        for descriptor in signed{
            let expected=plan.native_descriptor(descriptor.handler_id,image)?;
            if *descriptor!=expected ||
               descriptors.insert(descriptor.handler_id,descriptor).is_some(){
                return Err(Fault::InvalidPlan(
                    "native Actor manifest has duplicate or mismatched Handler metadata".into()
                ));
            }
        }
        let library=image.resource::<NativeCode>().ok_or_else(||
            Fault::InvalidPlan("native Actor release has no library".into())
        )?;
        descriptors.into_iter().map(|(id,descriptor)|{
            unsafe{library.resolve_stackless_entry(&descriptor.symbol)}
                .map(|entry|(id,entry)).map_err(|error|Fault::InvalidPlan(
                    format!("native Actor entrypoint missing: {error:?}")
                ))
        }).collect()
    }
    /// # Safety
    /// The provided native step function MUST be resolved from the
    /// authenticated, pinned CodeImage with the generated exact C ABI.
    pub unsafe fn spawn_native(
        vm:&Vm,capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,
        quantum:usize,handler_id:u32,entry:NativeEntrypoint,
    )->Result<Self,VmActorBridgeError>{
        Self::start(vm,capacity,plan,image,initial,quantum,
            Mode::native(handler_id,entry))
    }
    fn start(
        vm:&Vm,capacity:usize,plan:Arc<ActorPlan>,
        image:Arc<CodeImage>,initial:WireValue,
        quantum:usize,mode:Mode,
    )->Result<Self,VmActorBridgeError>{
        if quantum==0{return Err(VmActorBridgeError::InvalidBudget);}
        let store=Arc::new(ActorStore::new_pinned(
            &plan,&initial,0,Arc::clone(&image),
        ).map_err(VmActorBridgeError::Invalid)?);
        let driver=Arc::new(Driver{
            scheduler:vm.scheduler_handle(),
            code:Mutex::new(CodeBinding{plan,image,mode}),
            store,quantum,capacity,native_slice_budget:AtomicUsize::new(0),
            actor:Mutex::new(Weak::new()),
            inner:Mutex::new(Inner{
                queue:VecDeque::new(),current:None,
                scheduled:false,inflight:0,frozen:false,
            }),
            slices:AtomicUsize::new(0),
            closing:AtomicBool::new(false),
        });
        let task=Arc::clone(&driver);
        let actor=Arc::new(vm.spawn(capacity,
            move|call:VmActorCall,_:&ActorContext|{
                task.accept(call);
                ActorDecision::Continue
            }
        ).map_err(VmActorBridgeError::Runtime)?);
        *lock(&driver.actor)=Arc::downgrade(&actor);
        let shutdown=Arc::downgrade(&driver);
        vm.register_shutdown_hook(move||{
            if let Some(driver)=shutdown.upgrade(){
                driver.cancel_queued();
            }
        }).map_err(VmActorBridgeError::Runtime)?;
        Ok(Self{actor,driver})
    }
    pub fn actor(&self)->&ActorRef<VmActorCall>{&self.actor}
    /// Ensure an async waiter and this Actor use the SAME VM Scheduler.
    /// Actor IDs from two VMs are not globally unique.
    pub(crate) fn uses_scheduler(&self,handle:&SchedulerHandle)->bool{
        self.driver.scheduler.same_scheduler(handle)
    }
    /// Observe the exact CodeImage currently used for NEW Handler turns.
    /// The returned Arc keeps that release alive even if a later
    /// additive upgrade changes the dispatch binding.
    pub fn current_code_image(&self)->Arc<CodeImage>{
        Arc::clone(&lock(&self.driver.code).image)
    }
    pub(crate) fn freeze_queue(&self){lock(&self.driver.inner).frozen=true;}
    pub(crate) fn reopen_queue(&self){
        let mut inner=lock(&self.driver.inner);
        let status=self.actor.status();
        if status.closed{
            drop(inner);
            self.driver.cancel_queued();
            return;
        }
        if status.pause_requested{return;}
        inner.frozen=false;
        if !inner.scheduled&&!inner.queue.is_empty()&&!self.driver.closing.load(Ordering::Acquire){
            inner.scheduled=true;
            if !self.driver.scheduler.enqueue(Arc::clone(&self.driver) as Arc<dyn Runnable>){
                inner.scheduled=false;
                drop(inner);
                self.driver.cancel_queued();
            }
        }
    }
    fn release_boundary(&self,pause:&ActorPause<VmActorCall>,queue:&Inner)->Option<usize>{
        let queued=if queue.frozen{queue.queue.len()}else{0};
        (!self.driver.closing.load(Ordering::Acquire)&&queue.current.is_none()&&
            queue.inflight==queued&&pause.belongs_to(&self.actor)&&pause.is_quiescent_with_queued_work(queued))
            .then_some(queued)
    }
    pub(crate) fn queued_at_boundary(&self,pause:&ActorPause<VmActorCall>)->Option<usize>{
        self.release_boundary(pause,&lock(&self.driver.inner))
    }
    /// Final process-local group release check. The ActorStore's actual
    /// pinned image must be the SAME Arc as the cooperative executable
    /// binding. A revisioned state publication cannot silently substitute
    /// a different release while the Actor remains frozen.
    pub(crate) fn verify_paused_binding(
        &self,pause:&ActorPause<VmActorCall>
    )->bool{
        let queue=lock(&self.driver.inner);
        if self.release_boundary(pause,&queue).is_none(){
            return false;
        }
        let binding=lock(&self.driver.code);
        let pinned=self.driver.store.snapshot_release(
            binding.plan.contract()
        );
        let valid=matches!(pinned,Ok((_,_,ref image))
            if Arc::ptr_eq(image,&binding.image));
        valid && self.release_boundary(pause,&queue).is_some()
    }
    /// Capture the exact original release under the same pause and
    /// binding locks used for migration. A batch owns this receipt
    /// until either all releases pass, or a rollback is requested.
    pub(crate) fn prepare_rollback(
        &self,pause:&ActorPause<VmActorCall>
    )->Result<BindingRollbackReceipt,Fault>{
        let queue=lock(&self.driver.inner);
        if self.release_boundary(pause,&queue).is_none(){
            return Err(Fault::InvalidPlan("Actor rollback snapshot has active work".into()));
        }
        let binding=lock(&self.driver.code);
        let (revision,state,image)=self.driver.store.snapshot_release(
            binding.plan.contract()
        )?;
        // One revision for migration, another for a possible rollback.
        // Never accept a transaction that can commit but cannot reverse
        // solely because the u64 revision counter has been exhausted.
        if revision>u64::MAX-2{
            return Err(Fault::InvalidPlan(
                "Actor hot-upgrade cannot reserve rollback revision".into()
            ));
        }
        if !Arc::ptr_eq(&image,&binding.image){
            return Err(Fault::InvalidPlan("Actor rollback snapshot image mismatch".into()));
        }
        Ok(BindingRollbackReceipt{
            previous_plan:Arc::clone(&binding.plan),
            previous_image:image,previous_state:(*state).clone(),
            previous_revision:revision,
            previous_mode:binding.mode.clone(),
            installed_image:Arc::clone(&binding.image),
            installed_revision:revision,
        })
    }
    /// Reverse one completed cutover without reopening the Actor.
    /// The ActorStore CAS rejects any outside mutation since migration.
    pub(crate) fn rollback_paused(
        &self,pause:&ActorPause<VmActorCall>,receipt:&BindingRollbackReceipt
    )->Result<u64,Fault>{
        let queue=lock(&self.driver.inner);
        if self.release_boundary(pause,&queue).is_none(){
            return Err(Fault::InvalidPlan("Actor rollback has active work".into()));
        }
        let mut binding=lock(&self.driver.code);
        // The installed release may be MIR or native; what matters
        // for a safe reversal is the EXACT installed CodeImage Arc,
        // its revision and the original pinned execution binding.
        if !Arc::ptr_eq(&binding.image,&receipt.installed_image){
            return Err(Fault::InvalidPlan("Actor rollback installed image changed".into()));
        }
        if self.release_boundary(pause,&queue).is_none(){
            return Err(Fault::Cancelled);
        }
        let revision=self.driver.store.rollback_paused_upgrade(
            &receipt.previous_plan,&binding.plan,
            receipt.installed_revision,&receipt.installed_image,
            receipt.previous_revision,&receipt.previous_state,
            Arc::clone(&receipt.previous_image)
        )?;
        let retired=std::mem::replace(&mut *binding,CodeBinding{
            plan:Arc::clone(&receipt.previous_plan),
            image:Arc::clone(&receipt.previous_image),
            mode:receipt.previous_mode.clone(),
        });
        drop(binding);
        drop(queue);
        drop(retired);
        Ok(revision)
    }
    /// Commit an additive state-schema and MIR Handler upgrade at an
    /// authentic, quiescent VM Actor safepoint. The token is retained by
    /// the caller: resume it ONLY after the complete cutover succeeds.
    ///
    /// No request admitted after the pause boundary can use the old
    /// Handler: the serialized Driver binding and ActorStore revision
    /// transition are both completed before the pause token resumes.
    ///
    /// This first cutover supports MIR-to-MIR upgrades. Native changes
    /// additionally require release signature/symbol/ABI verification.
    /// Pure preflight for a group release. This does not reserve the
    /// ActorStore revision, so the actual cutover still performs the
    /// authoritative CAS and may fail closed on concurrent mutation.
    pub(crate) fn preflight_mir_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:&ActorPlan,next_image:&CodeImage,
    )->Result<(),Fault>{
        self.preflight_release_paused(pause,next_plan,next_image,false,false)
    }
    fn preflight_release_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:&ActorPlan,next_image:&CodeImage,allow_native:bool,explicit:bool,
    )->Result<(),Fault>{
        let pending=lock(&self.driver.inner);
        if self.release_boundary(pause,&pending).is_none(){
            return Err(Fault::InvalidPlan(
                "Actor preflight requires no outstanding VM work".into()
            ));
        }
        let binding=lock(&self.driver.code);
        if (!allow_native && !matches!(binding.mode,Mode::Mir)) ||
           next_image.state_schema!=next_plan.contract().version ||
           next_image.version<=binding.image.version ||
           next_image.release_id==binding.image.release_id{
            return Err(Fault::InvalidPlan(
                "Actor upgrade release identity or mode invalid".into()
            ));
        }
        let (revision,state,pinned)=self.driver.store.snapshot_release(
            binding.plan.contract()
        )?;
        if revision>u64::MAX-2{
            return Err(Fault::InvalidPlan(
                "Actor upgrade has insufficient revision headroom for rollback".into()
            ));
        }
        if pinned.version!=binding.image.version ||
           pinned.release_id!=binding.image.release_id{
            return Err(Fault::InvalidPlan(
                "Actor state and executable CodeImage differ".into()
            ));
        }
        if explicit{
            binding.plan.contract().require_upgrade_handlers(next_plan.contract())
                .map_err(|e|Fault::InvalidPlan(e.0))?;
        }else{
            binding.plan.contract().migrate_state(next_plan.contract(),&state)
                .map_err(|e|Fault::InvalidValue(e.0))?;
        }
        // Repeat the safepoint observation under the VM coordination
        // locks to reject a shutdown that started during preflight.
        if self.release_boundary(pause,&pending).is_none(){
            return Err(Fault::Cancelled);
        }
        Ok(())
    }
    /// Prepare a MIR/native-to-native group cutover without modifying state.
    /// Caller must authenticate the complete native release and the
    /// signed descriptor; this checks its identity and resolves its
    /// symbol before any Actor in the group can be switched.
    ///
    /// # Safety
    /// Native library and its transitive dependencies MUST already be
    /// authenticated and immutable. Symbol lookup is not a C ABI proof.
    pub(crate) unsafe fn preflight_native_manifest_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:&ActorPlan,next_image:&CodeImage,
        signed:&NativeHandlerDescriptor,
    )->Result<(),Fault>{
        unsafe{self.preflight_native_manifest_set_paused(
            pause,next_plan,next_image,std::slice::from_ref(signed),false
        )}
    }
    pub(crate) unsafe fn preflight_native_manifest_set_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:&ActorPlan,next_image:&CodeImage,
        signed:&[NativeHandlerDescriptor],complete:bool,
    )->Result<(),Fault>{
        self.preflight_release_paused(pause,next_plan,next_image,true,false)?;
        unsafe{Self::resolve_manifest_entries(next_plan,next_image,signed,complete)}?;
        Ok(())
    }
    pub fn upgrade_mir_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
    )->Result<(u64,WireValue),Fault>{
        self.switch_paused(pause,next_plan,next_image,Mode::Mir,None)
    }
    /// Perform a fully prepared native Handler cutover while admission
    /// remains paused. The descriptor MUST originate in the authenticated
    /// signed release; this method cannot verify the signature by itself.
    /// All symbol/ABI checks precede the state migration, so failure
    /// leaves the original Handler and ActorStore unchanged.
    ///
    /// # Safety
    /// NativeCode and its dependencies must be trusted, immutable and
    /// authenticated. An exported symbol is not proof of machine-code ABI.
    pub unsafe fn upgrade_native_manifest_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&NativeHandlerDescriptor,
    )->Result<(u64,WireValue),Fault>{
        unsafe{self.upgrade_native_manifest_set_paused(
            pause,next_plan,next_image,std::slice::from_ref(signed),false
        )}
    }
    /// Replace the complete native dispatch table and state while paused.
    /// The old table remains CodeImage-pinned in any rollback receipt.
    ///
    /// # Safety
    /// All descriptors, the immutable image and its dependencies must be
    /// authenticated together before this method is called.
    pub unsafe fn upgrade_native_manifest_all_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&[NativeHandlerDescriptor],
    )->Result<(u64,WireValue),Fault>{
        unsafe{self.upgrade_native_manifest_set_paused(
            pause,next_plan,next_image,signed,true
        )}
    }
    pub(crate) unsafe fn upgrade_native_manifest_set_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&[NativeHandlerDescriptor],complete:bool,
    )->Result<(u64,WireValue),Fault>{
        let entries=unsafe{Self::resolve_manifest_entries(
            &next_plan,&next_image,signed,complete
        )}?;
        self.switch_paused(pause,next_plan,next_image,
            Mode::Native{entries:Arc::new(entries)},None)
    }
    pub(crate) fn preflight_code_change(&self,pause:&ActorPause<VmActorCall>,next:&ActorPlan,image:&CodeImage)->Result<(),Fault>{
        self.preflight_release_paused(pause,next,image,true,true)
    }
    pub(crate) unsafe fn commit_native_migration(
        &self,pause:&ActorPause<VmActorCall>,next:Arc<ActorPlan>,image:Arc<CodeImage>,
        descriptors:(&[NativeHandlerDescriptor],bool),staged:(&BindingRollbackReceipt,WireValue),
    )->Result<(u64,WireValue),Fault>{
        let entries=unsafe{Self::resolve_manifest_entries(&next,&image,descriptors.0,descriptors.1)}?;
        self.switch_paused(pause,next,image,Mode::Native{entries:Arc::new(entries)},Some(staged))
    }
    fn switch_paused(
        &self,pause:&ActorPause<VmActorCall>,
        next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        next_mode:Mode,staged:Option<(&BindingRollbackReceipt,WireValue)>,
    )->Result<(u64,WireValue),Fault>{
        // Lock order matches Driver::run preparation: queue then code.
        // External work leases guarantee an invocation cannot remain
        // active when the pause is truly quiescent.
        let pending=lock(&self.driver.inner);
        if self.release_boundary(pause,&pending).is_none(){
            return Err(Fault::InvalidPlan(
                "VM Actor has unfinished Handler continuations".into()
            ));
        }
        let mut binding=lock(&self.driver.code);
        // The first pause check happened before acquiring the Driver
        // coordination locks. Shutdown may have closed the mailbox in
        // between; revalidate the original non-cloneable capability at
        // the actual state/code cutover boundary.
        if self.release_boundary(pause,&pending).is_none(){
            return Err(Fault::Cancelled);
        }
        if matches!(next_mode,Mode::Mir) && !matches!(binding.mode,Mode::Mir){
            return Err(Fault::InvalidPlan(
                "native Handler upgrade requires verified native binding".into()
            ));
        }
        let migrated=if let Some((receipt,state))=staged{
            self.driver.store.upgrade_staged(&binding.plan,&next_plan,Arc::clone(&next_image),
                (receipt.previous_revision,&receipt.previous_image),state)
        }else{
            self.driver.store.upgrade_additive(&binding.plan,&next_plan,Arc::clone(&next_image))
        }?;
        let previous=std::mem::replace(&mut *binding,CodeBinding{
            plan:next_plan,image:next_image,mode:next_mode,
        });
        drop(binding);
        drop(pending);
        // Destructors for the retired CodeImage must never run while
        // holding Driver queue/route locks.
        drop(previous);
        Ok(migrated)
    }
    /// Close message ingress and cancel only queued, not-yet-started
    /// continuations. A Handler already executing a slice may still
    /// complete, like any ordinary VM Actor in-flight turn.
    pub fn close(&self)->usize{
        self.actor.close();
        self.driver.cancel_queued()
    }
    pub fn store(&self)->&Arc<ActorStore>{&self.driver.store}
    /// Override the scheduler's step budget for this Actor's stackless native
    /// Handler. The quantum supplied at spawn remains a hard upper bound.
    /// Changes take effect at the next slice; None restores the scheduler budget.
    pub fn set_native_slice_budget(&self, steps: Option<std::num::NonZeroUsize>) {
        self.driver.native_slice_budget.store(steps.map_or(0, |n| n.get()), Ordering::Relaxed);
    }
    pub fn executed_slices(&self)->usize{
        self.driver.slices.load(Ordering::Acquire)
    }
    pub fn try_call(&self,handler_id:u32,arguments:Vec<Value>)
        ->Result<mpsc::Receiver<Result<WireValue,Fault>>,SendError<VmActorCall>>{
        let (reply,rx)=mpsc::channel();
        self.actor.try_send(VmActorCall::new(handler_id,arguments,reply))?;
        Ok(rx)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::time::Duration;
    use celc_parser::parse;
    fn sample()->(Arc<ActorPlan>,Arc<CodeImage>){
        let program=parse(r#"
            actor Counter{
                state{count:u64=0}
                Put(next:u64):u64 ->
                    state.count=next,
                    return state.count
                .
            }
        "#).unwrap();
        (Arc::new(ActorPlan::compile(&program,"Counter",1).unwrap()),
         Arc::new(CodeImage::new(1,[1;32],1,())))
    }
    fn next_compatible_plan()->Arc<ActorPlan>{
        let updated=parse(r#"
            actor Counter{
                state{count:u64=0}
                Put(next:u64):u64 ->
                    state.count=next,
                    return state.count
                .
            }
        "#).unwrap();
        Arc::new(ActorPlan::compile(&updated,"Counter",2).unwrap())
    }
    fn multi_handler_plan(version:u32)->Arc<ActorPlan>{
        let ast=parse(r#"actor Counter{
            state{count:u64=0}
            Put(next:u64):u64 ->
                state.count=next,
                return state.count
            .
            Get():u64 -> return state.count.
        }"#).unwrap();
        Arc::new(ActorPlan::compile(&ast,"Counter",version).unwrap())
    }
    #[test]
    fn complete_native_manifest_rejects_missing_duplicate_or_changed_handler_before_cutover(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=sample();
        let bridge=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),Arc::clone(&image),
            old.contract().state_initial.clone(),1
        ).unwrap();
        let pause=bridge.actor().request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        let next=multi_handler_plan(2);
        let target=Arc::new(CodeImage::new(2,[2;32],2,()));
        let put=next.native_descriptor(1,&target).unwrap();
        let get=next.native_descriptor(2,&target).unwrap();
        let mut variants=vec![vec![],vec![put.clone()],vec![put.clone(),put.clone()]];
        let mut wrong=get.clone();wrong.code_version+=1;
        variants.push(vec![put.clone(),wrong]);
        let mut wrong=get.clone();wrong.symbol.push('x');
        variants.push(vec![put.clone(),wrong]);
        let mut wrong=get;wrong.release_id[0]^=1;
        variants.push(vec![put,wrong]);
        for descriptors in variants{
            // No fixture image has native code. Metadata rejection must
            // precede even the missing-library lookup and Actor admission.
            let spawn=unsafe{CooperativeVmActor::spawn_manifest_native_all(
                &vm,4,Arc::clone(&next),Arc::clone(&target),
                next.contract().state_initial.clone(),1,&descriptors
            )};
            let reason=match spawn{
                Err(VmActorBridgeError::Invalid(Fault::InvalidPlan(reason)))=>reason,
                _=>panic!("invalid complete manifest must fail before spawn"),
            };
            assert_ne!(reason,"native Actor release has no library");
            let result=unsafe{bridge.upgrade_native_manifest_all_paused(
                &pause,Arc::clone(&next),Arc::clone(&target),&descriptors
            )};
            assert_eq!(result,Err(Fault::InvalidPlan(reason)));
            assert_eq!(bridge.store().snapshot(),(0,old.contract().state_initial.clone()));
            assert!(Arc::ptr_eq(&bridge.current_code_image(),&image));
            assert!(pause.is_quiescent());
        }
        assert!(pause.resume());
        vm.shutdown();
    }
    #[test]
    fn manifest_native_rejects_release_fingerprint_and_abi_mismatches(){
        let vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let original=plan.native_descriptor(1,&image).unwrap();
        let mut variants=Vec::new();
        let mut wrong=original.clone();wrong.frame_fingerprint[0]^=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.frame_size+=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.code_version+=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.release_id[0]^=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.state_schema+=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.actor_type_id^=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.handler_directory_hash[0]^=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.abi_major+=1;
        variants.push(wrong);
        let mut wrong=original.clone();wrong.symbol.push('x');
        variants.push(wrong);
        for descriptor in variants{
            // Safety: validation fails before reaching native lookup.
            let result=unsafe{CooperativeVmActor::spawn_manifest_native(
                &vm,4,Arc::clone(&plan),Arc::clone(&image),
                plan.contract().state_initial.clone(),1,&descriptor
            )};
            assert!(matches!(result,Err(VmActorBridgeError::Invalid(
                Fault::InvalidPlan(_)
            ))));
        }
        assert!(!vm.scheduler_handle().is_stopped());
    }
    #[test]
    fn manifest_native_requires_loaded_code_after_correct_identity(){
        let vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let descriptor=plan.native_descriptor(1,&image).unwrap();
        // Safety: no native pointer is reached with this fixture.
        let result=unsafe{CooperativeVmActor::spawn_manifest_native(
            &vm,4,Arc::clone(&plan),Arc::clone(&image),
            plan.contract().state_initial.clone(),1,&descriptor
        )};
        assert!(matches!(result,Err(VmActorBridgeError::Invalid(
            Fault::InvalidPlan(_)
        ))));
    }

    #[test]
    fn loaded_native_bridge_rejects_images_without_library_before_spawn(){
        let vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        // Safety: no external pointer is called; image lacks native
        // library and must be rejected before symbol resolution.
        let failure=unsafe{CooperativeVmActor::spawn_loaded_native(
            &vm,4,Arc::clone(&plan),image,
            plan.contract().state_initial.clone(),1,1
        )};
        assert!(matches!(failure,Err(VmActorBridgeError::Invalid(
            Fault::InvalidPlan(_)
        ))));
    }
    #[test]
    fn loaded_native_bridge_rejects_unknown_handler_before_symbol_lookup(){
        let vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let failure=unsafe{CooperativeVmActor::spawn_loaded_native(
            &vm,4,Arc::clone(&plan),image,
            plan.contract().state_initial.clone(),1,999
        )};
        assert!(matches!(failure,Err(VmActorBridgeError::Invalid(_))));
    }

    // Never actually called: validates the code-binding transition and
    // rollback identity without executing unauthenticated native code.
    unsafe extern "C" fn rollback_binding_stub(
        _frame:*mut u8,_fuel:*mut u32
    )->i32{2}
    unsafe extern "C" fn rollback_second_binding_stub(
        _frame:*mut u8,_fuel:*mut u32
    )->i32{1}
    #[test]
    fn native_rollback_retains_exact_original_entrypoint_and_code_pin(){
        let mut vm=Vm::new(1,1).unwrap();
        let plan=multi_handler_plan(1);
        let image=Arc::new(CodeImage::new(1,[1;32],1,()));
        // SAFETY: no Handler is invoked; this stub only tests paused bindings.
        let original_entries=Arc::new(BTreeMap::from([
            (1,rollback_binding_stub as NativeEntrypoint),
            (2,rollback_second_binding_stub as NativeEntrypoint),
        ]));
        let bridge=CooperativeVmActor::start(
            &vm,4,Arc::clone(&plan),Arc::clone(&image),
            plan.contract().state_initial.clone(),1,
            Mode::Native{entries:Arc::clone(&original_entries)}
        ).unwrap();
        let pause=bridge.actor().request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        let next=multi_handler_plan(2);
        let next_image=Arc::new(CodeImage::new(2,[2;32],2,()));
        // A safe MIR-only release must still reject an old native binding.
        assert!(bridge.preflight_mir_paused(&pause,&next,&next_image).is_err());
        assert!(bridge.preflight_release_paused(&pause,&next,&next_image,true,false).is_ok());
        let mut receipt=bridge.prepare_rollback(&pause).unwrap();
        let (revision,_)=bridge.switch_paused(
            &pause,next,Arc::clone(&next_image),
            Mode::Native{entries:Arc::new(BTreeMap::from([
                (1,rollback_second_binding_stub as NativeEntrypoint),
                (2,rollback_binding_stub as NativeEntrypoint),
            ]))},None
        ).unwrap();
        receipt.mark_installed(next_image,revision);
        assert_eq!(bridge.rollback_paused(&pause,&receipt).unwrap(),2);
        let binding=lock(&bridge.driver.code);
        assert!(Arc::ptr_eq(&binding.image,&image));
        assert!(matches!(&binding.mode,Mode::Native{entries}
            if Arc::ptr_eq(entries,&original_entries)));
        let Mode::Native{entries}=&binding.mode else{panic!("native table lost")};
        assert!(std::ptr::fn_addr_eq(entries[&1],rollback_binding_stub as NativeEntrypoint));
        assert!(std::ptr::fn_addr_eq(entries[&2],rollback_second_binding_stub as NativeEntrypoint));
        drop(binding);
        assert!(pause.is_quiescent());
        assert_eq!(bridge.store().snapshot().1,plan.contract().state_initial);
        vm.shutdown();
    }
    #[test]
    fn native_installed_binding_can_reverse_to_original_mir_while_paused(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&plan),image,
            plan.contract().state_initial.clone(),1
        ).unwrap();
        let pause=bridge.actor().request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        let mut receipt=bridge.prepare_rollback(&pause).unwrap();
        let next_plan=next_compatible_plan();
        let next_image=Arc::new(CodeImage::new(2,[2;32],2,()));
        let (revision,_)=bridge.switch_paused(
            &pause,next_plan,Arc::clone(&next_image),
            Mode::native(1,rollback_binding_stub),None
        ).unwrap();
        receipt.mark_installed(next_image,revision);
        assert_eq!(bridge.current_code_image().version,2);
        assert_eq!(bridge.rollback_paused(&pause,&receipt).unwrap(),2);
        assert_eq!(bridge.current_code_image().version,1);
        assert_eq!(bridge.store().snapshot().0,2);
        assert!(pause.resume());
        let result=bridge.try_call(1,vec![Value::U64(42)]).unwrap();
        assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(42)));
        vm.shutdown();
    }

    #[test]
    fn native_upgrade_rejects_unbound_descriptor_without_touching_actor(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let actor=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let next_image=Arc::new(CodeImage::new(2,[2;32],1,()));
        let descriptor=plan.native_descriptor(1,&next_image).unwrap();
        let mut invalid=descriptor.clone();
        invalid.frame_fingerprint[0]^=1;
        let pause=actor.actor().request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        // Safety: a wrong descriptor is refused before native lookup.
        let outcome=unsafe{actor.upgrade_native_manifest_paused(
            &pause,Arc::clone(&plan),Arc::clone(&next_image),&invalid
        )};
        assert!(matches!(outcome,Err(Fault::InvalidPlan(_))));
        assert_eq!(actor.current_code_image().version,1);
        assert_eq!(actor.store().snapshot().0,0);
        // Even a matching descriptor cannot make an image lacking the
        // authenticated native library load an arbitrary entry pointer.
        let outcome=unsafe{actor.upgrade_native_manifest_paused(
            &pause,Arc::clone(&plan),next_image,&descriptor
        )};
        assert!(matches!(outcome,Err(Fault::InvalidPlan(_))));
        assert_eq!(actor.current_code_image().version,1);
        assert!(pause.resume());
        vm.shutdown();
    }
    #[test]
    fn paused_actor_migrates_state_and_dispatches_next_message_on_new_code(){
        let mut vm=Vm::new(2,1).unwrap();
        let (old,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,8,Arc::clone(&old),
            Arc::clone(&image),old.contract().state_initial.clone(),1).unwrap();
        let first=bridge.try_call(1,vec![Value::U64(17)]).unwrap();
        assert_eq!(first.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(17)));
        let source=r#"
            actor Counter{
                state{count:u64=0, previous:u64=99}
                Put(next:u64):u64 ->
                    state.previous=state.count,
                    state.count=next,
                    return state.previous
                .
            }
        "#;
        let upgraded=Arc::new(ActorPlan::compile(
            &parse(source).unwrap(),"Counter",2).unwrap());
        let next_image=Arc::new(CodeImage::new(2,[2;32],2,()));
        let pause=bridge.actor().request_pause_after_drain().unwrap();
        let deadline=std::time::Instant::now()+Duration::from_secs(5);
        while !pause.is_quiescent(){
            assert!(std::time::Instant::now()<deadline);
            std::thread::yield_now();
        }
        let (revision,migrated)=bridge.upgrade_mir_paused(
            &pause,Arc::clone(&upgraded),Arc::clone(&next_image)
        ).unwrap();
        assert_eq!(revision,2);
        assert_eq!(upgraded.contract().read_state_field(&migrated,1).unwrap(),
            Value::U64(17));
        assert_eq!(upgraded.contract().read_state_field(&migrated,2).unwrap(),
            Value::U64(99));
        assert_eq!(bridge.current_code_image().version,2);
        assert_eq!(bridge.current_code_image().release_id,[2;32]);
        assert!(pause.resume());
        let after=bridge.try_call(1,vec![Value::U64(25)]).unwrap();
        assert_eq!(after.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(17)));
        let (revision,state)=bridge.store().snapshot();
        assert_eq!(revision,3);
        assert_eq!(upgraded.contract().read_state_field(&state,1).unwrap(),
            Value::U64(25));
        assert_eq!(upgraded.contract().read_state_field(&state,2).unwrap(),
            Value::U64(17));
        vm.shutdown();
    }
    #[test]
    fn upgrade_refuses_unfinished_external_work_before_state_cutover(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let lease=bridge.actor().try_begin_external_work().unwrap();
        let pause=bridge.actor().request_pause_after_drain().unwrap();
        assert!(!pause.is_quiescent());
        let upgraded=next_compatible_plan();
        let next_image=Arc::new(CodeImage::new(2,[2;32],2,()));
        assert!(bridge.upgrade_mir_paused(
            &pause,Arc::clone(&upgraded),next_image
        ).is_err());
        assert_eq!(bridge.current_code_image().version,1);
        assert_eq!(bridge.store().snapshot().0,0);
        drop(lease);
        assert!(pause.is_quiescent());
        let next_image=Arc::new(CodeImage::new(2,[2;32],2,()));
        assert!(bridge.upgrade_mir_paused(
            &pause,upgraded,next_image
        ).is_ok());
        assert_eq!(bridge.store().snapshot().0,1);
        assert!(pause.resume());
        vm.shutdown();
    }

    #[test]
    fn mir_upgrade_fails_closed_on_wrong_actor_or_stale_release(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=sample();
        let first=CooperativeVmActor::spawn(&vm,4,Arc::clone(&old),
            Arc::clone(&image),old.contract().state_initial.clone(),1).unwrap();
        let other=CooperativeVmActor::spawn(&vm,4,Arc::clone(&old),
            image,old.contract().state_initial.clone(),1).unwrap();
        let wrong=other.actor().request_pause_after_drain().unwrap();
        let next=Arc::new(CodeImage::new(2,[2;32],1,()));
        assert!(first.upgrade_mir_paused(
            &wrong,Arc::clone(&old),Arc::clone(&next)
        ).is_err());
        assert_eq!(first.store().snapshot().0,0);
        assert!(wrong.resume());
        let pause=first.actor().request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        assert!(first.upgrade_mir_paused(
            &pause,Arc::clone(&old),
            Arc::new(CodeImage::new(1,[3;32],1,()))
        ).is_err());
        assert_eq!(first.store().snapshot().0,0);
        assert!(pause.resume());
        let call=first.try_call(1,vec![Value::U64(4)]).unwrap();
        assert_eq!(call.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(4)));
        vm.shutdown();
    }
    #[test]
    fn cooperative_slices_preserve_fifo_and_commit_each_handler_once(){
        let mut vm=Vm::new(2,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,8,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let first=bridge.try_call(1,vec![Value::U64(13)]).unwrap();
        let second=bridge.try_call(1,vec![Value::U64(21)]).unwrap();
        assert_eq!(first.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(13)));
        assert_eq!(second.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(21)));
        assert!(bridge.executed_slices()>2,
            "each Handler must yield across more than one scheduling slice");
        let (revision,state)=bridge.store().snapshot();
        assert_eq!(revision,2);
        assert_eq!(plan.contract().read_state_field(&state,1).unwrap(),
            Value::U64(21));
        vm.shutdown();
    }

    #[test]
    fn boundary_pause_preserves_admitted_driver_queue_and_waits_for_external_work(){
        use crate::vm_actor_upgrade_batch::PausedCooperativeUpgradeBatch;

        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let unrelated=bridge.actor().try_begin_external_work().unwrap();
        let (reply,receiver)=mpsc::channel();
        // Model a call transferred to the driver that has yet to start.
        let queued=Queued{
            call:VmActorCall{
                handler_id:1,arguments:vec![Value::U64(17)],reply:reply.into(),
            },
            _lease:bridge.actor().try_begin_external_work().unwrap(),
        };
        {
            let mut inner=lock(&bridge.driver.inner);
            inner.queue.push_back(queued);
            inner.inflight+=1;
        }
        let batch=PausedCooperativeUpgradeBatch::acquire_preserving_mailboxes(&[&bridge]).unwrap();
        assert!(!batch.all_quiescent());
        drop(unrelated);
        assert!(batch.all_quiescent());
        assert_eq!(receiver.try_recv(),Err(mpsc::TryRecvError::Empty));
        assert_eq!(bridge.store().snapshot().0,0);
        assert_eq!(batch.cancel().unwrap(),1);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)).unwrap(),Ok(WireValue::U64(17)));
        assert_eq!(bridge.store().snapshot().0,1);
        vm.shutdown();
    }
    #[test]
    fn vm_shutdown_cancels_pending_driver_queue_without_explicit_bridge_close(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let (reply,receiver)=mpsc::channel();
        let lease=bridge.actor().try_begin_external_work().unwrap();
        {
            let mut inner=lock(&bridge.driver.inner);
            inner.queue.push_back(Queued{
                call:VmActorCall{
                    handler_id:1,arguments:vec![Value::U64(17)],reply:reply.into(),
                },
                _lease:lease,
            });
            inner.inflight+=1;
        }
        assert_eq!(bridge.actor().status().external_work,1);
        // No CooperativeVmActor::close invocation: the VM owns cleanup.
        vm.shutdown();
        assert_eq!(receiver.recv_timeout(Duration::from_secs(3)).unwrap(),
            Err(Fault::Cancelled));
        assert_eq!(bridge.actor().status().external_work,0);
        assert_eq!(bridge.driver.inner.lock().unwrap().inflight,0);
    }

    #[test]
    fn vm_shutdown_cancels_parked_handler_without_losing_code_pin(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let (reply,receiver)=mpsc::channel();
        let lease=bridge.actor().try_begin_external_work().unwrap();
        let queued=Queued{
            call:VmActorCall{
                handler_id:1,arguments:vec![Value::U64(23)],reply:reply.into(),
            },
            _lease:lease,
        };
        let active=bridge.driver.prepare(queued).ok().unwrap();
        assert!(active.invocation.slice(1),
            "the Handler must yield with one-instruction budget");
        {
            let mut inner=lock(&bridge.driver.inner);
            inner.current=Some(active);
            inner.inflight+=1;
        }
        vm.shutdown();
        assert_eq!(receiver.recv_timeout(Duration::from_secs(3)).unwrap(),
            Err(Fault::Cancelled));
        assert_eq!(bridge.actor().status().external_work,0);
        assert_eq!(bridge.store().snapshot().0,0,
            "shutdown must not publish a partially evaluated state");
    }

    #[test]
    fn rejected_handler_does_not_stall_following_cooperative_requests(){
        let mut vm=Vm::new(2,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let invalid=bridge.try_call(999,vec![]).unwrap();
        let valid=bridge.try_call(1,vec![Value::U64(31)]).unwrap();
        assert!(matches!(
            invalid.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(Fault::InvalidValue(_))
        ));
        assert_eq!(valid.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(31)));
        assert_eq!(bridge.store().snapshot().0,1);
        vm.shutdown();
    }

    #[test]
    fn explicit_close_cancels_unstarted_work_and_releases_actor_lease(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        // Inject one admitted, not-yet-started continuation while the
        // Driver is quiescent. The test deliberately avoids timing races
        // with worker scheduling to prove exact cancellation ownership.
        let lease=bridge.actor().try_begin_external_work().unwrap();
        let (reply,receiver)=mpsc::channel();
        {
            let mut inner=lock(&bridge.driver.inner);
            inner.queue.push_back(Queued{
                call:VmActorCall{
                    handler_id:1,arguments:vec![Value::U64(8)],reply:reply.into(),
                },
                _lease:lease,
            });
            inner.inflight+=1;
        }
        assert_eq!(bridge.actor().status().external_work,1);
        assert_eq!(bridge.close(),1);
        assert_eq!(receiver.recv_timeout(Duration::from_secs(3)).unwrap(),
            Err(Fault::Cancelled));
        assert_eq!(bridge.actor().status().external_work,0);
        assert_eq!(bridge.store().snapshot().0,0);
        assert_eq!(bridge.close(),0);
        vm.shutdown();
    }

    #[test]
    fn cooperative_handler_keeps_pause_barrier_until_all_slices_finish(){
        let mut vm=Vm::new(1,1).unwrap();
        let (plan,image)=sample();
        let bridge=CooperativeVmActor::spawn(&vm,4,Arc::clone(&plan),
            image,plan.contract().state_initial.clone(),1).unwrap();
        let result=bridge.try_call(1,vec![Value::U64(99)]).unwrap();
        // First ensure the admitted Handler has acquired its external
        // work lease. A pause racing BEFORE dispatch may legitimately
        // reject that call instead of pretending it was already active.
        let started=std::time::Instant::now()+Duration::from_secs(5);
        while bridge.executed_slices()==0{
            assert!(std::time::Instant::now()<started);
            std::thread::yield_now();
        }
        let pause=bridge.actor().request_pause_after_drain().unwrap();
        assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(99)));
        let deadline=std::time::Instant::now()+Duration::from_secs(5);
        while !pause.is_quiescent(){
            assert!(std::time::Instant::now()<deadline);
            std::thread::yield_now();
        }
        assert_eq!(bridge.store().snapshot().0,1);
        assert!(pause.resume());
        vm.shutdown();
    }
}
