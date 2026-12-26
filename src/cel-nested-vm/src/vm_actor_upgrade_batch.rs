//! A process-local group safepoint for cooperative VM Actors.
//! Signed code_change stages every member before switching dispatch.
//! A mid-commit conflict retains the pause tokens for rollback and
//! recovery. This API coordinates Actors within one process.
use std::sync::Arc;
use cel_code_lifetime::CodeImage;
use cel_runtime::{ActorPauseBatch,PauseBatchError};
use cel_schema::Value as WireValue;
use crate::actor::{ActorPlan,NativeHandlerDescriptor};
use crate::vm_actor_bridge::VmActorCall;
use crate::vm_actor_cooperative::{CooperativeVmActor,BindingRollbackReceipt};
use crate::Fault;

#[derive(Debug,Clone,PartialEq,Eq)]
pub enum CooperativeBatchError{
    Pause(PauseBatchError),
    NotQuiescent,
    AlreadyApplied,
    NotApplied,
    /// Some Actors have already switched. Ingress stays frozen:
    /// do not interpret this as automatic rollback.
    Partial{completed:usize,cause:Fault},
    RollbackConflict{remaining:usize,cause:Fault},
    Reverted{rolled_back:usize,cause:Fault},
}
impl From<PauseBatchError> for CooperativeBatchError{
    fn from(error:PauseBatchError)->Self{Self::Pause(error)}
}
/// Holds every Actor's noncloneable pause token throughout a release.
/// Dropping an unfinished batch deliberately does NOT resume ingress.
#[must_use="complete or explicitly cancel the group pause"]
pub struct PausedCooperativeUpgradeBatch<'a>{
    actors:Vec<&'a CooperativeVmActor>,
    pauses:Option<ActorPauseBatch<VmActorCall>>,
    applied:usize,
    target:Option<Arc<CodeImage>>,
    receipts:Vec<(usize,BindingRollbackReceipt)>,
}
impl<'a> PausedCooperativeUpgradeBatch<'a>{
    /// Duplicate Actor mailboxes are rejected before any pause is taken.
    /// If a later pause fails, the underlying admission routine attempts
    /// to release all earlier tokens and reports interrupted recovery.
    pub fn acquire(
        actors:&[&'a CooperativeVmActor]
    )->Result<Self,CooperativeBatchError>{
        Self::acquire_mode(actors,false)
    }
    /// Fence new admission and preserve FIFO entries at the next real
    /// Handler boundary. Active continuations still finish on old code.
    pub fn acquire_preserving_mailboxes(
        actors:&[&'a CooperativeVmActor]
    )->Result<Self,CooperativeBatchError>{
        Self::acquire_mode(actors,true)
    }
    fn acquire_mode(actors:&[&'a CooperativeVmActor],preserve:bool)->Result<Self,CooperativeBatchError>{
        let addresses=actors.iter().map(|actor|actor.actor())
            .collect::<Vec<_>>();
        let pauses=if preserve{
            let pauses=ActorPauseBatch::acquire_at_boundaries(&addresses)?;
            for actor in actors{actor.freeze_queue();}
            pauses
        }else{ActorPauseBatch::acquire(&addresses)?};
        Ok(Self{
            actors:actors.to_vec(),pauses:Some(pauses),
            applied:0,target:None,receipts:Vec::new(),
        })
    }
    pub fn len(&self)->usize{self.actors.len()}
    pub fn is_empty(&self)->bool{self.actors.is_empty()}
    pub fn all_quiescent(&self)->bool{
        self.pauses.as_ref().is_some_and(|p|p.len()==self.actors.len()&&
            self.actors.iter().zip(p.pauses()).all(|(actor,pause)|actor.queued_at_boundary(pause).is_some()))
    }
    pub fn completed(&self)->usize{self.applied}
    /// Switch every paused Actor to the same typed MIR release.
    /// The caller owns both the new release's trusted CodeImage and
    /// the full pause set; no ingress opens until resume_all().
    ///
    /// This is a sequential, fail-closed group cutover, NOT an atomic
    /// group transaction. A partial failure keeps all Actors paused.
    pub fn upgrade_all_mir(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        self.upgrade_all_mir_inner(next_plan,next_image,|_|Ok(()))
    }
    /// A private commit boundary used to exercise deterministic
    /// mid-batch failures in tests. Production always supplies a
    /// no-op; no untrusted callback is part of the release API.
    fn upgrade_all_mir_inner(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        mut before_commit:impl FnMut(usize)->Result<(),Fault>,
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        if self.target.is_some() || self.applied!=0{
            return Err(CooperativeBatchError::AlreadyApplied);
        }
        let pauses=self.pauses.as_ref()
            .ok_or(CooperativeBatchError::NotApplied)?;
        if !self.all_quiescent(){
            return Err(CooperativeBatchError::NotQuiescent);
        }
        // Reject predictable schema, image and Handler incompatibility
        // across the WHOLE batch before changing even the first Actor.
        // ActorStore CAS still remains authoritative at final switch.
        for (actor,pause) in self.actors.iter().zip(pauses.pauses()){
            if let Err(cause)=actor.preflight_mir_paused(
                pause,&next_plan,&next_image
            ){
                return Err(CooperativeBatchError::Partial{completed:0,cause});
            }
        }
        // Snapshot every pre-cutover binding while ALL peers are paused.
        // The receipts permit reversal of already committed actors if a
        // later authoritative CAS fails after successful preflight.
        let mut prepared=Vec::with_capacity(self.actors.len());
        for (actor,pause) in self.actors.iter().zip(pauses.pauses()){
            let receipt=actor.prepare_rollback(pause)
                .map_err(|cause|CooperativeBatchError::Partial{
                    completed:0,cause,
                })?;
            prepared.push(receipt);
        }
        let mut updates=Vec::with_capacity(self.actors.len());
        for (index,((actor,pause),mut receipt)) in self.actors.iter()
            .zip(pauses.pauses()).zip(prepared).enumerate(){
            if let Err(cause)=before_commit(index){
                return Err(CooperativeBatchError::Partial{
                    completed:self.applied,cause,
                });
            }
            match actor.upgrade_mir_paused(
                pause,Arc::clone(&next_plan),Arc::clone(&next_image)
            ){
                Ok((revision,state))=>{
                    receipt.mark_installed(Arc::clone(&next_image),revision);
                    self.receipts.push((index,receipt));
                    self.applied+=1;
                    updates.push((revision,state));
                },
                Err(cause)=>return Err(CooperativeBatchError::Partial{
                    completed:self.applied,cause,
                }),
            }
        }
        self.target=Some(Arc::clone(&next_image));
        Ok(updates)
    }
    /// Switch every paused MIR/native Actor in this group to an authenticated
    /// stackless native Handler using ONE target CodeImage and descriptor.
    /// All ABI, symbol and schema checks precede the first state change.
    /// Failed authoritative commits preserve pauses and rollback receipts.
    ///
    /// # Safety
    /// The native release signature, transitive library dependencies and
    /// C ABI/frame manifest MUST be authenticated by the caller.
    /// This method cannot attest the native machine code itself.
    pub unsafe fn upgrade_all_native_manifest(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&NativeHandlerDescriptor,
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        self.upgrade_all_native_manifest_inner(
            next_plan,next_image,std::slice::from_ref(signed),false,|_|Ok(())
        )
    }
    /// Switch the entire authenticated Handler directory for every Actor.
    /// Reject incomplete or duplicate tables before changing any state.
    ///
    /// # Safety
    /// The full descriptor set, native image and dependencies must be
    /// authenticated together and match the compiler-generated frame ABI.
    pub unsafe fn upgrade_all_native_manifests(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&[NativeHandlerDescriptor],
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        unsafe{self.upgrade_all_native_manifest_inner(
            next_plan,next_image,signed,true,|_|Ok(())
        )}
    }
    unsafe fn upgrade_all_native_manifest_inner(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&[NativeHandlerDescriptor],complete:bool,
        mut before_commit:impl FnMut(usize)->Result<(),Fault>,
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        if self.target.is_some()||self.applied!=0{
            return Err(CooperativeBatchError::AlreadyApplied);
        }
        let pauses=self.pauses.as_ref()
            .ok_or(CooperativeBatchError::NotApplied)?;
        if !self.all_quiescent(){
            return Err(CooperativeBatchError::NotQuiescent);
        }
        // Every native entrypoint and typed state migration is checked
        // before the first release is installed.
        let mut prepared=Vec::with_capacity(self.actors.len());
        for (actor,pause) in self.actors.iter().zip(pauses.pauses()){
            let checked=if complete{
                unsafe{actor.preflight_native_manifest_set_paused(
                    pause,&next_plan,&next_image,signed,true
                )}
            }else{
                unsafe{actor.preflight_native_manifest_paused(
                    pause,&next_plan,&next_image,&signed[0]
                )}
            };
            checked.map_err(|cause|CooperativeBatchError::Partial{
                completed:0,cause,
            })?;
            prepared.push(actor.prepare_rollback(pause)
                .map_err(|cause|CooperativeBatchError::Partial{
                    completed:0,cause,
                })?);
        }
        let mut updates=Vec::with_capacity(self.actors.len());
        for (index,((actor,pause),mut receipt)) in self.actors.iter()
            .zip(pauses.pauses()).zip(prepared).enumerate(){
            if let Err(cause)=before_commit(index){
                return Err(CooperativeBatchError::Partial{
                    completed:self.applied,cause,
                });
            }
            match unsafe{actor.upgrade_native_manifest_set_paused(
                pause,Arc::clone(&next_plan),
                Arc::clone(&next_image),signed,complete
            )}{
                Ok((revision,state))=>{
                    receipt.mark_installed(Arc::clone(&next_image),revision);
                    self.receipts.push((index,receipt));
                    self.applied+=1;
                    updates.push((revision,state));
                },
                Err(cause)=>return Err(CooperativeBatchError::Partial{
                    completed:self.applied,cause,
                }),
            }
        }
        self.target=Some(Arc::clone(&next_image));
        Ok(updates)
    }
    /// Like upgrade_all_mir_or_rollback, but for a verified native
    /// target. Rollback restores the exact original MIR/native binding
    /// while its original CodeImage remains pinned by the receipt.
    /// A failed reversal retains every pause for supervised recovery.
    ///
    /// # Safety
    /// Caller must authenticate the signed release, native dependencies
    /// and generated frame ABI before invoking this function.
    pub unsafe fn upgrade_all_native_manifest_or_rollback(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&NativeHandlerDescriptor,
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        match unsafe{self.upgrade_all_native_manifest(
            next_plan,next_image,signed
        )}{
            Ok(updates)=>Ok(updates),
            Err(CooperativeBatchError::Partial{completed,cause})
                if completed>0=>{
                match self.rollback_all(){
                    Ok(rolled_back)=>Err(CooperativeBatchError::Reverted{
                        rolled_back,cause,
                    }),
                    Err(error)=>Err(error),
                }
            },
            Err(error)=>Err(error),
        }
    }
    /// Complete-directory equivalent of the legacy single-Handler upgrade.
    /// A failed partial cutover restores each Actor's original full table.
    ///
    /// # Safety
    /// Every descriptor, native dependency and frame ABI must be trusted
    /// as part of the same authenticated release.
    pub unsafe fn upgrade_all_native_manifests_or_rollback(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        signed:&[NativeHandlerDescriptor],
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        match unsafe{self.upgrade_all_native_manifests(
            next_plan,next_image,signed
        )}{
            Ok(updates)=>Ok(updates),
            Err(CooperativeBatchError::Partial{completed,cause})
                if completed>0=>{
                match self.rollback_all(){
                    Ok(rolled_back)=>Err(CooperativeBatchError::Reverted{
                        rolled_back,cause,
                    }),
                    Err(error)=>Err(error),
                }
            },
            Err(error)=>Err(error),
        }
    }
    /// Evaluate every authenticated code_change on an isolated snapshot
    /// before publishing any member. The same pause tokens and revision
    /// receipts protect the final code and state swaps.
    ///
    /// # Safety
    /// The plan must originate in the same authenticated release as the
    /// descriptors, image, and trusted native dependency closure.
    pub unsafe fn upgrade_signed_code_change(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        descriptors:&[NativeHandlerDescriptor],complete:bool,
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        if self.target.is_some()||self.applied!=0{return Err(CooperativeBatchError::AlreadyApplied);}
        if !self.all_quiescent(){return Err(CooperativeBatchError::NotQuiescent);}
        let pauses=self.pauses.as_ref().ok_or(CooperativeBatchError::NotApplied)?;
        let reject=|cause|CooperativeBatchError::Partial{completed:0,cause};
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(30);
        let mut budget=crate::eval::Options{deadline:Some(deadline),max_output_bytes:0,..Default::default()};
        let mut staged=Vec::with_capacity(self.actors.len());
        let mut bytes=0usize;
        for (actor,pause) in self.actors.iter().zip(pauses.pauses()){
            actor.preflight_code_change(pause,&next_plan,&next_image).map_err(reject)?;
            let receipt=actor.prepare_rollback(pause).map_err(reject)?;
            let migrated=receipt.stage_migration(&next_plan,&mut budget).map_err(reject)?;
            let size=cel_schema::encode(&migrated).map_err(|error|reject(Fault::InvalidPlan(format!("invalid staged state: {error:?}"))))?.len();
            bytes=bytes.checked_add(size)
                .ok_or_else(||reject(Fault::MemoryExceeded))?;
            staged.push((receipt,migrated));
        }
        if std::time::Instant::now()>=deadline{return Err(reject(Fault::DeadlineExceeded));}
        let mut updates=Vec::with_capacity(staged.len());
        for (index,((actor,pause),(mut receipt,migrated))) in self.actors.iter()
            .zip(pauses.pauses()).zip(staged).enumerate(){
            let result=unsafe{actor.commit_native_migration(pause,Arc::clone(&next_plan),
                Arc::clone(&next_image),(descriptors,complete),(&receipt,migrated))};
            match result{
                Ok((revision,state))=>{
                    receipt.mark_installed(Arc::clone(&next_image),revision);
                    self.receipts.push((index,receipt));
                    self.applied+=1;
                    updates.push((revision,state));
                },
                Err(cause) if self.applied!=0=>{
                    let rolled_back=self.rollback_all()?;
                    return Err(CooperativeBatchError::Reverted{rolled_back,cause});
                },
                Err(cause)=>return Err(reject(cause)),
            }
        }
        self.target=Some(next_image);
        Ok(updates)
    }
    /// Attempt a full batch release; on a mid-cutover error, reverse
    /// every completed migration while retaining all pause tokens.
    /// A failed rollback is returned explicitly and leaves ingress
    /// frozen for supervised reconciliation.
    pub fn upgrade_all_mir_or_rollback(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        self.upgrade_all_mir_or_rollback_inner(
            next_plan,next_image,|_|Ok(())
        )
    }
    fn upgrade_all_mir_or_rollback_inner(
        &mut self,next_plan:Arc<ActorPlan>,next_image:Arc<CodeImage>,
        before_commit:impl FnMut(usize)->Result<(),Fault>,
    )->Result<Vec<(u64,WireValue)>,CooperativeBatchError>{
        match self.upgrade_all_mir_inner(next_plan,next_image,before_commit){
            Ok(results)=>Ok(results),
            Err(CooperativeBatchError::Partial{completed,cause})
                if completed>0=>{
                match self.rollback_all(){
                    Ok(rolled_back)=>Err(CooperativeBatchError::Reverted{
                        rolled_back,cause,
                    }),
                    Err(error)=>Err(error),
                }
            },
            Err(error)=>Err(error),
        }
    }
    /// Reverse successful migrations in reverse order. Each receipt
    /// checks its own pause and exact installed revision and image.
    /// An unrelated member's closure does not block those reversals.
    ///
    /// Successfully rolled-back Actors retain monotonic revisions:
    /// upgrade r->r+1 and rollback r+1->r+2. The original state and
    /// Handler release are restored; no old revision is reused.
    pub fn rollback_all(&mut self)->Result<usize,CooperativeBatchError>{
        let pauses=self.pauses.as_ref()
            .ok_or(CooperativeBatchError::NotApplied)?;
        let mut restored=0;
        while let Some((index,receipt))=self.receipts.last(){
            match self.actors[*index].rollback_paused(
                &pauses.pauses()[*index],receipt
            ){
                Ok(_)=>{
                    self.receipts.pop();
                    self.applied-=1;
                    restored+=1;
                },
                Err(cause)=>return Err(CooperativeBatchError::RollbackConflict{
                    remaining:self.receipts.len(),cause,
                }),
            }
        }
        self.target=None;
        Ok(restored)
    }
    /// Resume only a fully upgraded batch whose every active CodeImage
    /// matches the target. On failure, preserve all remaining tokens
    /// for explicit recovery; never silently unfreeze a mixed release.
    // The Err variant deliberately carries the batch back so the caller
    // can retry or unwind it; boxing would lose that in-place recovery.
    #[allow(clippy::result_large_err)]
    pub fn resume_all(mut self)
      ->Result<usize,(CooperativeBatchError,Self)>{
        if self.target.is_none() || self.applied!=self.actors.len(){
            return Err((CooperativeBatchError::NotApplied,self));
        }
        if !self.all_quiescent(){
            return Err((CooperativeBatchError::NotQuiescent,self));
        }
        let target=self.target.as_ref().expect("checked target");
        let pauses=self.pauses.as_ref().expect("pause tokens held");
        if self.actors.iter().zip(pauses.pauses()).any(|(actor,pause)|{
            let image=actor.current_code_image();
            !Arc::ptr_eq(&image,target) ||
            !actor.verify_paused_binding(pause)
        }){
            return Err((CooperativeBatchError::NotApplied,self));
        }
        let queued=self.actors.iter().zip(pauses.pauses())
            .map(|(actor,pause)|actor.queued_at_boundary(pause)).collect::<Option<Vec<_>>>();
        let Some(queued)=queued else{return Err((CooperativeBatchError::NotQuiescent,self));};
        let paused=self.pauses.take().expect("pause tokens held");
        let result=paused.resume_all_with_queued_work(&queued);
        for actor in &self.actors{actor.reopen_queue();}
        match result{
            Ok(count)=>Ok(count),
            Err((error,remaining))=>{
                self.pauses=Some(remaining);
                Err((CooperativeBatchError::Pause(error),self))
            }
        }
    }
    /// Reopen a group WITHOUT migrating (for cancelled preflight).
    /// Disallowed after any Actor switched to a new release.
    pub fn cancel(self)->Result<usize,CooperativeBatchError>{
        if self.applied!=0{
            return Err(CooperativeBatchError::AlreadyApplied);
        }
        // ActorPauseBatch::cancel consumes all capabilities while
        // attempting every resume. It reports the number of completed
        // releases on interruption; no consumed token can be returned.
        let pauses=self.pauses.expect("owned group pauses");
        let result=pauses.cancel().map_err(CooperativeBatchError::Pause);
        for actor in &self.actors{actor.reopen_queue();}
        result
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    use std::time::{Duration,Instant};
    use cel_code_lifetime::CodeImage;
    use cel_runtime::Vm;
    use celc_parser::parse;
    use celc_mir::sum_layout::Value;
    fn version(version:u32)->(Arc<ActorPlan>,Arc<CodeImage>){
        let source=if version==1{
            r#"actor Counter{
                state{count:u64=0}
                Put(value:u64):u64 ->
                    state.count=value,
                    return state.count
                .
            }"#
        }else{
            r#"actor Counter{
                state{count:u64=0, previous:u64=99}
                Put(value:u64):u64 ->
                    state.previous=state.count,
                    state.count=value,
                    return state.previous
                .
            }"#
        };
        let plan=Arc::new(ActorPlan::compile(
            &parse(source).unwrap(),"Counter",version,
        ).unwrap());
        (plan,Arc::new(CodeImage::new(
            version as u64,[version as u8;32],version,(),
        )))
    }
    fn until(mut done:impl FnMut()->bool){
        let deadline=Instant::now()+Duration::from_secs(5);
        while !done(){
            assert!(Instant::now()<deadline,"group safepoint timeout");
            std::thread::yield_now();
        }
    }
    #[test]
    fn group_pauses_and_resumes_two_actors_only_after_both_upgrade(){
        let mut vm=Vm::new(2,1).unwrap();
        let (old,image)=version(1);
        let left=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),Arc::clone(&image),
            old.contract().state_initial.clone(),1,
        ).unwrap();
        let right=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1,
        ).unwrap();
        for (actor,value) in [(&left,11),(&right,19)]{
            assert_eq!(actor.try_call(1,vec![Value::U64(value)])
                .unwrap().recv_timeout(Duration::from_secs(5)).unwrap(),
                Ok(WireValue::U64(value)));
        }
        let mut batch=PausedCooperativeUpgradeBatch::acquire(
            &[&left,&right]
        ).unwrap();
        until(||batch.all_quiescent());
        let (next,image)=version(2);
        assert_eq!(batch.upgrade_all_mir(
            Arc::clone(&next),Arc::clone(&image)
        ).unwrap().len(),2);
        assert_eq!(batch.completed(),2);
        assert_eq!(batch.resume_all().ok(),Some(2));
        assert_eq!(left.try_call(1,vec![Value::U64(23)])
            .unwrap().recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(11)));
        assert_eq!(right.try_call(1,vec![Value::U64(29)])
            .unwrap().recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(19)));
        assert_eq!(left.current_code_image().version,2);
        assert_eq!(right.current_code_image().version,2);
        vm.shutdown();
    }
    #[test]
    fn native_group_preflight_rejects_missing_library_before_any_cutover(){
        let mut vm=Vm::new(2,1).unwrap();
        let (old,image)=version(1);
        let first=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),Arc::clone(&image),
            old.contract().state_initial.clone(),1
        ).unwrap();
        let second=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1
        ).unwrap();
        let mut batch=PausedCooperativeUpgradeBatch::acquire(
            &[&first,&second]
        ).unwrap();
        until(||batch.all_quiescent());
        let (plan,next_image)=version(2);
        let descriptor=plan.native_descriptor(1,&next_image).unwrap();
        // Safety: the test image contains no NativeCode, so the
        // preflight fails before any native pointer can be invoked.
        let result=unsafe{batch.upgrade_all_native_manifest_or_rollback(
            plan,next_image,&descriptor
        )};
        assert!(matches!(
            result,Err(CooperativeBatchError::Partial{
                completed:0,cause:Fault::InvalidPlan(_)
            })
        ));
        assert_eq!(batch.completed(),0);
        for actor in [&first,&second]{
            assert!(actor.actor().is_paused());
            assert_eq!(actor.current_code_image().version,1);
            assert_eq!(actor.store().snapshot().0,0);
        }
        assert_eq!(batch.cancel(),Ok(2));
        vm.shutdown();
    }
    #[test]
    fn native_group_rejects_tampered_release_descriptor_before_symbol_lookup(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=version(1);
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1
        ).unwrap();
        let mut batch=PausedCooperativeUpgradeBatch::acquire(
            &[&actor]
        ).unwrap();
        until(||batch.all_quiescent());
        let (plan,next_image)=version(2);
        let mut descriptor=plan.native_descriptor(1,&next_image).unwrap();
        descriptor.frame_fingerprint[0]^=0x80;
        // Safety: tampering is detected before any library access.
        let result=unsafe{batch.upgrade_all_native_manifest(
            plan,next_image,&descriptor
        )};
        assert!(matches!(
            result,Err(CooperativeBatchError::Partial{
                completed:0,cause:Fault::InvalidPlan(_)
            })
        ));
        assert_eq!(actor.current_code_image().version,1);
        assert_eq!(batch.completed(),0);
        assert_eq!(batch.cancel(),Ok(1));
        vm.shutdown();
    }

    #[test]
    fn mid_batch_failure_auto_reverts_prior_actor_and_keeps_group_paused(){
        let mut vm=Vm::new(2,1).unwrap();
        let (old,image)=version(1);
        let first=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),Arc::clone(&image),
            old.contract().state_initial.clone(),1
        ).unwrap();
        let second=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1
        ).unwrap();
        let mut batch=PausedCooperativeUpgradeBatch::acquire(
            &[&first,&second]
        ).unwrap();
        until(||batch.all_quiescent());
        let (next,image)=version(2);
        let result=batch.upgrade_all_mir_or_rollback_inner(
            next,image,|index|{
                if index==1{
                    Err(Fault::InvalidPlan(
                        "injected second Actor commit failure".into()
                    ))
                }else{Ok(())}
            }
        );
        assert!(matches!(result,
            Err(CooperativeBatchError::Reverted{
                rolled_back:1,cause:Fault::InvalidPlan(_)
            })
        ));
        assert_eq!(batch.completed(),0);
        assert_eq!(first.current_code_image().version,1);
        assert_eq!(second.current_code_image().version,1);
        assert_eq!(first.store().snapshot().0,2);
        assert_eq!(second.store().snapshot().0,0);
        assert!(first.actor().is_paused());
        assert!(second.actor().is_paused());
        assert_eq!(batch.cancel(),Ok(2));
        let result=first.try_call(1,vec![Value::U64(18)]).unwrap();
        assert_eq!(result.recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(18)));
        vm.shutdown();
    }

    #[test]
    fn group_rollback_restores_two_actor_states_without_reusing_revisions(){
        let mut vm=Vm::new(2,1).unwrap();
        let (old,image)=version(1);
        let first=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),Arc::clone(&image),
            old.contract().state_initial.clone(),1
        ).unwrap();
        let second=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1
        ).unwrap();
        for (actor,value) in [(&first,11),(&second,22)]{
            assert_eq!(actor.try_call(1,vec![Value::U64(value)])
                .unwrap().recv_timeout(Duration::from_secs(5)).unwrap(),
                Ok(WireValue::U64(value)));
        }
        let mut batch=PausedCooperativeUpgradeBatch::acquire(
            &[&first,&second]
        ).unwrap();
        until(||batch.all_quiescent());
        let (next,image)=version(2);
        assert_eq!(batch.upgrade_all_mir(next,image).unwrap().len(),2);
        assert_eq!(batch.completed(),2);
        assert_eq!(batch.rollback_all(),Ok(2));
        assert_eq!(batch.completed(),0);
        for (actor,value) in [(&first,11),(&second,22)]{
            assert_eq!(actor.current_code_image().version,1);
            let (revision,state)=actor.store().snapshot();
            assert_eq!(revision,3);
            assert_eq!(old.contract().read_state_field(&state,1).unwrap(),
                Value::U64(value));
            assert!(actor.actor().is_paused());
        }
        assert_eq!(batch.cancel(),Ok(2));
        assert_eq!(first.try_call(1,vec![Value::U64(31)]).unwrap()
            .recv_timeout(Duration::from_secs(5)).unwrap(),
            Ok(WireValue::U64(31)));
        vm.shutdown();
    }
    #[test]
    fn group_rollback_detects_outside_store_mutation_and_retains_pauses(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=version(1);
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1
        ).unwrap();
        let mut batch=PausedCooperativeUpgradeBatch::acquire(&[&actor])
            .unwrap();
        until(||batch.all_quiescent());
        let (next,image)=version(2);
        assert_eq!(batch.upgrade_all_mir(
            Arc::clone(&next),image
        ).unwrap().len(),1);
        let (third,image3)=version(3);
        actor.store().upgrade_additive(&next,&third,image3).unwrap();
        assert!(matches!(batch.rollback_all(),
            Err(CooperativeBatchError::RollbackConflict{remaining:1,..})
        ));
        assert!(actor.actor().is_paused());
        assert_eq!(batch.completed(),1);
        drop(batch);
        vm.shutdown();
    }

    #[test]
    fn group_rejects_resume_before_every_actor_has_migrated(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=version(1);
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1,
        ).unwrap();
        let batch=PausedCooperativeUpgradeBatch::acquire(&[&actor]).unwrap();
        assert!(batch.all_quiescent());
        let (error,batch)=match batch.resume_all(){
            Ok(_)=>panic!("unmigrated group must stay frozen"),
            Err(error)=>error,
        };
        assert_eq!(error,CooperativeBatchError::NotApplied);
        assert!(actor.actor().is_paused());
        assert_eq!(batch.cancel().ok(),Some(1));
        vm.shutdown();
    }
    #[test]
    fn batch_preflight_rejects_incompatible_actor_before_first_cutover(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=version(1);
        let left=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),Arc::clone(&image),
            old.contract().state_initial.clone(),1,
        ).unwrap();
        let right=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1,
        ).unwrap();
        let mut batch=PausedCooperativeUpgradeBatch::acquire(
            &[&left,&right]
        ).unwrap();
        assert!(batch.all_quiescent());
        let (next,_)=version(2);
        let wrong_image=Arc::new(CodeImage::new(2,[2;32],1,()));
        assert!(matches!(
            batch.upgrade_all_mir(next,wrong_image),
            Err(CooperativeBatchError::Partial{completed:0,..})
        ));
        assert_eq!(left.current_code_image().version,1);
        assert_eq!(right.current_code_image().version,1);
        assert_eq!(left.store().snapshot().0,0);
        assert_eq!(right.store().snapshot().0,0);
        assert!(left.actor().is_paused());
        assert!(right.actor().is_paused());
        assert_eq!(batch.cancel().ok(),Some(2));
        vm.shutdown();
    }

    #[test]
    fn group_resume_rejects_external_state_code_binding_divergence(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=version(1);
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1,
        ).unwrap();
        let mut batch=PausedCooperativeUpgradeBatch::acquire(&[&actor])
            .unwrap();
        let (next,new_image)=version(2);
        assert_eq!(batch.upgrade_all_mir(
            Arc::clone(&next),Arc::clone(&new_image)
        ).unwrap().len(),1);
        // Simulate an out-of-band state/code writer bypassing the VM's
        // CodeBinding lock while the Actor remains paused. The group
        // must NOT unfreeze an ActorStore/handler release mismatch.
        let (third,image3)=version(3);
        actor.store().upgrade_additive(
            &next,&third,image3
        ).unwrap();
        let (error,held)=match batch.resume_all(){
            Ok(_)=>panic!("divergent stored CodeImage must fail closed"),
            Err(error)=>error,
        };
        assert_eq!(error,CooperativeBatchError::NotApplied);
        assert!(actor.actor().is_paused());
        drop(held); // requires supervised reconciliation
        vm.shutdown();
    }

    #[test]
    fn duplicate_actor_fails_before_acquiring_any_pause(){
        let mut vm=Vm::new(1,1).unwrap();
        let (old,image)=version(1);
        let actor=CooperativeVmActor::spawn(
            &vm,4,Arc::clone(&old),image,
            old.contract().state_initial.clone(),1,
        ).unwrap();
        assert!(matches!(
            PausedCooperativeUpgradeBatch::acquire(&[&actor,&actor]),
            Err(CooperativeBatchError::Pause(
                PauseBatchError::DuplicateActor
            ))
        ));
        assert!(!actor.actor().status().pause_requested);
        vm.shutdown();
    }
}
