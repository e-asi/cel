//! Host-controlled process-local Actor release transaction.
//! Supports reversible inbox quiescence and state/CodeImage publication.
//! This is NOT an atomic distributed or external-I/O transaction.
use std::collections::HashSet;
use std::ops::Deref;
use cel_code_lifetime::{CodeRegistry,PublicationPermit};
use cel_runtime::{ActorPause,ActorPauseBatch,ActorRef,PauseBatchError};
use cel_schema::Schema;
use super::{
    BatchMigrationReceipt,ReleasePhase,UpgradeCoordinator,UpgradeError,
    VersionedCell,migrate_additive_paused_batch_bounded,
    ActorRouteError,VersionedActorRoute,verify_paused_routes,
    actor_route::fence_paused_routes,
};

#[derive(Debug,Clone,PartialEq,Eq)]
pub enum LiveReleaseError{
    Upgrade(UpgradeError),
    Pause(PauseBatchError),
    Route(ActorRouteError),
    NotQuiescent,
    NotMigrated,
    /// A migration committed, but state rollback encountered a
    /// concurrent Actor mutation. Retain pause tokens: FAIL CLOSED.
    RollbackConflict,
}
impl From<UpgradeError> for LiveReleaseError{
    fn from(error:UpgradeError)->Self{Self::Upgrade(error)}
}
impl From<PauseBatchError> for LiveReleaseError{
    fn from(error:PauseBatchError)->Self{Self::Pause(error)}
}
impl From<ActorRouteError> for LiveReleaseError{
    fn from(error:ActorRouteError)->Self{Self::Route(error)}
}

/// Final paused Actor group with the SAME exclusive CodeRegistry
/// writer permit as its release transaction. Keep this group alive
/// through final native callback/Handler verification AND resume.
/// Dropping without resume fails Actor admission closed, but naturally
/// releases the registry writer permit to allow supervised recovery.
#[must_use="verify native Handler routes, then resume Actors before releasing publisher ownership"]
pub struct PublishedActorBatch<'a,M:Send+'static>{
    paused:Option<ActorPauseBatch<M>>,
    publication:PublicationPermit<'a>,
}
impl<'a,M:Send+'static> Deref for PublishedActorBatch<'a,M>{
    type Target=ActorPauseBatch<M>;
    fn deref(&self)->&Self::Target{
        self.paused.as_ref().expect("published Actor pauses remain held")
    }
}
impl<'a,M:Send+'static> PublishedActorBatch<'a,M>{
    pub fn publication(&self)->&PublicationPermit<'a>{&self.publication}
    /// Revalidate all installed native routes immediately before allowing
    /// another Actor message. On failure, keep BOTH the publication writer
    /// permit and every pending pause token under caller ownership.
    ///
    /// The gate holds the CodeRegistry publication permit AND each
    /// native route's read lock through the actual Actor resume. This
    /// prevents an independent rebind/rollback writer from invalidating
    /// the verification just before ingress reopens.
    pub fn resume_verified(
        self,routes:&[&VersionedActorRoute<M>],registry:&CodeRegistry
    )->Result<usize,(LiveReleaseError,Self)>{
        if !self.publication.belongs_to(registry){
            return Err((LiveReleaseError::Route(
                ActorRouteError::ConcurrentPublication
            ),self));
        }
        let Some(paused)=self.paused.as_ref() else{
            return Err((LiveReleaseError::NotMigrated,self));
        };
        // Hold every route read guard until the Actor admissions are
        // reopened. A concurrent rebind/rollback writer cannot slip
        // between our final image check and the resume transition.
        let fence=match fence_paused_routes(paused,routes,registry){
            Ok(fence)=>fence,
            Err(error)=>return Err((LiveReleaseError::Route(error),self)),
        };
        let result=match self.resume_all(){
            Ok(count)=>Ok(count),
            Err((error,held))=>Err((LiveReleaseError::Pause(error),held)),
        };
        drop(fence);
        result
    }
    /// Release Actor ingress while the publication writer is still
    /// exclusively owned by this token group. If a shutdown interrupts
    /// partial resume, retain this permit with all remaining pauses.
    pub fn resume_all(mut self)
        ->Result<usize,(PauseBatchError,Self)>{
        let paused=self.paused.take().expect("paused release group exists");
        match paused.resume_all(){
            Ok(completed)=>Ok(completed),
            Err((error,remaining))=>{
                self.paused=Some(remaining);
                Err((error,self))
            }
        }
    }
}
/// Owns all exclusive Actor safepoints through a state-and-code-image
/// release. A host must PREPARE and PREFLIGHT the verified CodeImage
/// using UpgradeCoordinator before calling begin().
///
/// Dropping an unfinished session is deliberately fail-closed:
/// the noncloneable ActorPause capabilities are discarded without
/// reopening admission. Recovery requires explicit Actor supervision.
pub struct PausedReleaseSession<'a,M:Send+'static>{
    coordinator:&'a UpgradeCoordinator,
    publication:Option<PublicationPermit<'a>>,
    pauses:Option<ActorPauseBatch<M>>,
    cells:Vec<&'a VersionedCell>,
    schema:Schema,
    max_prepared_bytes:usize,
    receipt:Option<BatchMigrationReceipt>,
}
impl<'a,M:Send+'static> PausedReleaseSession<'a,M>{
    /// Acquire all Actor pauses as one group, or revoke every newly
    /// acquired pause if admission of a later Actor fails.
    ///
    /// The supplied Actor-to-state-cell association is a host contract.
    /// Duplicate ActorIds are rejected before any pause, and duplicate
    /// state cells are rejected before any actual migration.
    pub fn begin(
        coordinator:&'a UpgradeCoordinator,
        entries:&[(&ActorRef<M>,&'a VersionedCell)],
        schema:Schema,
        max_prepared_bytes:usize,
    )->Result<Self,LiveReleaseError>{
        let image=coordinator.preflight_image()?;
        if image.state_schema!=schema.version{
            return Err(LiveReleaseError::Upgrade(UpgradeError::WrongVersion));
        }
        let mut seen=HashSet::with_capacity(entries.len());
        if entries.iter().any(|(_,cell)|!seen.insert(
            *cell as *const VersionedCell as usize
        )){
            return Err(UpgradeError::StateConflict.into());
        }
        // Reserve the ONE process-local writer BEFORE freezing any
        // Actor. Failed admission drops the permit automatically.
        let publication=coordinator.acquire_publication()?;
        coordinator.verify_preflight_publication(&publication)?;
        let actors=entries.iter().map(|(actor,_)|*actor)
            .collect::<Vec<_>>();
        let pauses=ActorPauseBatch::acquire(&actors)?;
        Ok(Self{
            coordinator,
            publication:Some(publication),
            pauses:Some(pauses),
            cells:entries.iter().map(|(_,cell)|*cell).collect(),
            schema,max_prepared_bytes,receipt:None,
        })
    }
    pub fn len(&self)->usize{self.cells.len()}
    pub fn is_empty(&self)->bool{self.cells.is_empty()}
    /// Immutable access to ALL still-held pause tokens. A release
    /// controller can use these to rebind individual versioned
    /// native Handler routes BEFORE committing and re-opening ingress.
    pub fn paused_actors(&self)->Option<&[ActorPause<M>]>{
        self.pauses.as_ref().map(ActorPauseBatch::pauses)
    }
    pub fn all_quiescent(&self)->bool{
        self.pauses.as_ref().is_some_and(ActorPauseBatch::all_quiescent)
    }
    pub fn migrated(&self)->bool{self.receipt.is_some()}
    /// Pre-commit health-gate prerequisite for native Actor routes.
    /// Every paused Actor must have a matching, CodeImage-pinned
    /// VersionedActorRoute selected at the current registry default.
    /// This is an observational consistency check; the Host must
    /// serialize competing registry publishers through resume_all().
    pub fn verify_handler_routes(
        &self,routes:&[&VersionedActorRoute<M>],
        registry:&CodeRegistry,
    )->Result<(),LiveReleaseError>{
        let paused=self.pauses.as_ref()
            .ok_or(LiveReleaseError::NotMigrated)?;
        verify_paused_routes(paused,routes,registry)?;
        Ok(())
    }
    /// Migrate every quiescent state using the exact preflighted pin,
    /// then CAS-activate that image against the saved registry epoch.
    ///
    /// If activation fails, attempt to restore ALL Actor states before
    /// returning. If that rollback fails, leave the receipt and every
    /// pause capability owned here, and return RollbackConflict.
    pub fn migrate_and_activate(&mut self)->Result<usize,LiveReleaseError>{
        if self.receipt.is_some(){
            return Err(UpgradeError::InvalidPhase.into());
        }
        let pauses=self.pauses.as_ref().ok_or(LiveReleaseError::NotMigrated)?;
        if !pauses.all_quiescent(){return Err(LiveReleaseError::NotQuiescent);}
        let image=self.coordinator.preflight_image()?;
        let entries=pauses.pauses().iter().zip(self.cells.iter())
            .map(|(pause,cell)|(pause,*cell)).collect::<Vec<_>>();
        let receipt=migrate_additive_paused_batch_bounded(
            &entries,image,self.schema.clone(),self.max_prepared_bytes
        )?;
        // Nobody may dispatch through this Actor between the pause
        // gate and publication, but any separate VersionedCell writer
        // must still be detected via the CAS-bound receipt.
        if receipt.verify_published(&self.cells).is_err(){
            if receipt.rollback(&self.cells).is_err(){
                self.receipt=Some(receipt);
                return Err(LiveReleaseError::RollbackConflict);
            }
            return Err(UpgradeError::StateConflict.into());
        }
        let publication=self.publication.as_ref()
            .ok_or(LiveReleaseError::NotMigrated)?;
        if let Err(error)=self.coordinator.activate_permitted(publication){
            if receipt.rollback(&self.cells).is_err(){
                self.receipt=Some(receipt);
                return Err(LiveReleaseError::RollbackConflict);
            }
            return Err(error.into());
        }
        // A second independent coordinator may still attempt to
        // supersede this publication. Finalization rechecks the active
        // epoch, and any conflict leaves the Actor group frozen.
        self.receipt=Some(receipt);
        self.coordinator.start_migration()?;
        Ok(self.cells.len())
    }
    /// Require a still-valid migrated snapshot. This check makes no
    /// reservation; Actors must remain quiescent until release finish.
    pub fn verify_published(&self)->Result<(),LiveReleaseError>{
        if !self.all_quiescent(){return Err(LiveReleaseError::NotQuiescent);}
        self.receipt.as_ref().ok_or(LiveReleaseError::NotMigrated)?
            .verify_published(&self.cells)?;
        Ok(())
    }
    /// Public healthy publication requires EVERY native Actor route
    /// to be pinned to the exact active CodeImage before commit.
    /// Ordinary, non-versioned ActorRef handlers CANNOT be declared
    /// healthy through this API without registering a native route.
    /// The host must still fence other registry publishers, native ABI,
    /// async callbacks and external effects through the final resume.
    pub fn finish_healthy_with_routes(
        &mut self,routes:&[&VersionedActorRoute<M>],
        registry:&CodeRegistry,
    )->Result<PublishedActorBatch<'a,M>,LiveReleaseError>{
        self.verify_published()?;
        self.verify_handler_routes(routes,registry)?;
        self.finish(true)
    }
    /// Public rollback of unhealthy code/state while still paused.
    /// The host must use HandlerRebindReceipt::rollback for EACH
    /// changed handler before releasing this returned pause group.
    pub fn rollback_unhealthy(&mut self)
        ->Result<PublishedActorBatch<'a,M>,LiveReleaseError>{
        self.finish(false)
    }
    /// Finish the state and CodeRegistry publication while ALL Actors
    /// remain frozen, returning exclusive pause tokens to the Host.
    ///
    /// CRITICAL: A CodeRegistry default-image switch does NOT replace
    /// the existing FnMut/FFI handler code already captured by an Actor.
    /// The caller MUST verify its native Actor call route has been
    /// rebound to the committed CodeImage, with pinned old frames and
    /// async callbacks accounted for, BEFORE calling resume_all().
    ///
    /// healthy=false restores both previous states and CodeRegistry
    /// default, but still returns PAUSED Actors for explicit recovery.
    /// External network/disk side effects remain nonrollbackable.
    fn finish(&mut self,healthy:bool)
        ->Result<PublishedActorBatch<'a,M>,LiveReleaseError>{
        if !self.all_quiescent(){return Err(LiveReleaseError::NotQuiescent);}
        let receipt=self.receipt.as_ref().ok_or(LiveReleaseError::NotMigrated)?;
        let publisher=self.publication.as_ref()
            .ok_or(LiveReleaseError::NotMigrated)?;
        if healthy{
            receipt.verify_published(&self.cells)?;
            self.coordinator.commit_permitted(true,publisher)?;
        }else{
            // Verify both publication authority and cell consistency BEFORE
            // mutating either CodeRegistry or Actor cells. Commit the registry
            // rollback first so a failed commit_permitted never splits cell
            // state from CodeRegistry or breaks retry.
            self.coordinator.verify_rollback_publication()?;
            receipt.verify_published(&self.cells)
                .map_err(|_|LiveReleaseError::RollbackConflict)?;
            let rejected_version=*crate::lock(&self.coordinator.target);
            self.coordinator.commit_permitted(false,publisher)?;
            receipt.rollback(&self.cells)
                .map_err(|_|LiveReleaseError::RollbackConflict)?;
            if let Some(version)=rejected_version{
                self.coordinator.registry.retire_if_unpinned(version);
            }
        }
        self.receipt=None;
        // Carry the SAME writer permit into the final Actor resume:
        // competing direct CodeRegistry activations remain fenced.
        let paused=self.pauses.take().ok_or(LiveReleaseError::NotMigrated)?;
        let publication=self.publication.take()
            .ok_or(LiveReleaseError::NotMigrated)?;
        Ok(PublishedActorBatch{paused:Some(paused),publication})
    }
    /// Cancel an UNPUBLISHED, uncommitted release. Does not silently
    /// recover state if a migration receipt is still outstanding.
    pub fn cancel_prepared(&mut self)->Result<usize,LiveReleaseError>{
        if self.receipt.is_some(){
            return Err(UpgradeError::InvalidPhase.into());
        }
        if self.coordinator.phase()!=ReleasePhase::Preflight{
            return Err(UpgradeError::InvalidPhase.into());
        }
        self.coordinator.cancel_prepared()?;
        let pauses=self.pauses.take().ok_or(LiveReleaseError::NotMigrated)?;
        let outcome=pauses.cancel().map_err(LiveReleaseError::Pause);
        self.publication.take();
        outcome
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{mpsc,Arc};
    use std::sync::atomic::{AtomicUsize,Ordering};
    use crate::VersionedActorRoute;
    use std::time::{Duration,Instant};
    use cel_code_lifetime::{CodeImage,CodeRegistry};
    use cel_runtime::{Runtime,ActorDecision};
    use cel_schema::{Field,Kind,Value};

    fn image(version:u64)->CodeImage{
        CodeImage::new(version,[version as u8;32],version as u32,())
    }
    fn schema(version:u32)->Schema{
        let mut fields=vec![Field{
            id:1,name:"gold".into(),kind:Kind::I64,default:None
        }];
        if version==2{
            fields.push(Field{
                id:2,name:"energy".into(),kind:Kind::U64,
                default:Some(Value::U64(10))
            });
        }
        Schema{type_id:15,version,fields}
    }
    fn cell()->VersionedCell{
        VersionedCell::new(
            Arc::new(image(1)),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(7))]))
        ).unwrap()
    }
    fn coordinator(registry:Arc<CodeRegistry>)->UpgradeCoordinator{
        let release=UpgradeCoordinator::new(registry);
        release.prepare_verified(image(2)).unwrap();
        release.preflight(2).unwrap();
        release
    }
    #[test]
    fn two_runtimes_with_same_local_actor_id_have_distinct_safe_cutover(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut left_runtime=Runtime::new(1,1).unwrap();
        let mut right_runtime=Runtime::new(1,1).unwrap();
        let left=VersionedActorRoute::spawn(
            &left_runtime,3,registry.pin(1).unwrap(),
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let right=VersionedActorRoute::spawn(
            &right_runtime,3,registry.pin(1).unwrap(),
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        assert_eq!(left.actor().id(),right.actor().id());
        let first=cell();
        let second=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(left.actor(),&first),(right.actor(),&second)],
            schema(2),4096
        ).unwrap();
        assert!(session.all_quiescent());
        assert_eq!(session.migrate_and_activate(),Ok(2));
        let first_receipt=left.rebind(
            &session.paused_actors().unwrap()[0],
            &registry,[1;32],[2;32],
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let second_receipt=right.rebind(
            &session.paused_actors().unwrap()[1],
            &registry,[1;32],[2;32],
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let routes=[&left,&right];
        assert_eq!(session.verify_handler_routes(&routes,&registry),Ok(()));
        let pauses=session.finish_healthy_with_routes(&routes,&registry).unwrap();
        assert_eq!(verify_paused_routes(&pauses,&routes,&registry),Ok(()));
        drop(first_receipt);
        drop(second_receipt);
        assert!(matches!(pauses.resume_verified(&routes,&registry),Ok(2)));
        assert_eq!((first.version(),second.version()),(2,2));
        assert!(left.actor().try_send(5).is_ok());
        assert!(right.actor().try_send(6).is_ok());
        left_runtime.shutdown();
        right_runtime.shutdown();
    }
    #[test]
    fn final_resume_gate_rejects_mismatched_routes_and_keeps_actors_paused(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let route=VersionedActorRoute::spawn(
            &runtime,3,registry.pin(1).unwrap(),
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(route.actor(),&state)],schema(2),4096
        ).unwrap();
        assert!(session.all_quiescent());
        assert_eq!(session.migrate_and_activate(),Ok(1));
        let receipt=route.rebind(
            &session.paused_actors().unwrap()[0],
            &registry,[1;32],[2;32],
            |_:u64,_|ActorDecision::Continue,
        ).unwrap();
        let routes=[&route];
        let batch=session.finish_healthy_with_routes(&routes,&registry).unwrap();
        assert!(route.actor().is_paused());
        // A final gate is allowed to refuse a mismatched route set;
        // importantly it must return the original pause/permit owner.
        let (error,batch)=match batch.resume_verified(&[],&registry){
            Ok(_)=>panic!("mismatched route count must not reopen ingress"),
            Err(error)=>error,
        };
        assert_eq!(error,LiveReleaseError::Route(
            ActorRouteError::BatchLengthMismatch));
        assert!(route.actor().is_paused());
        assert_eq!(route.actor().try_send(9),
            Err(cel_runtime::SendError::Closed(9)));
        assert_eq!(verify_paused_routes(&batch,&routes,&registry),Ok(()));
        // A permit from another CodeRegistry is NOT authorization to
        // release this batch, even when versions happen to match.
        let foreign=CodeRegistry::new(image(2),2).unwrap();
        let (wrong,batch)=match batch.resume_verified(&routes,&foreign){
            Ok(_)=>panic!("foreign registry cannot authorize resume"),
            Err(result)=>result,
        };
        assert_eq!(wrong,LiveReleaseError::Route(
            ActorRouteError::ConcurrentPublication));
        assert!(route.actor().is_paused());
        drop(receipt);
        assert_eq!(batch.resume_verified(&routes,&registry).ok(),Some(1));
        assert!(route.actor().try_send(10).is_ok());
        runtime.shutdown();
    }

    #[test]
    fn duplicate_state_cell_is_rejected_before_any_actor_pauses(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(registry);
        let mut runtime=Runtime::new(1,1).unwrap();
        let a=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let b=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let state=cell();
        assert!(matches!(
            PausedReleaseSession::begin(
                &manager,&[(&a,&state),(&b,&state)],schema(2),4096
            ),Err(LiveReleaseError::Upgrade(UpgradeError::StateConflict))
        ));
        assert!(!a.status().pause_requested);
        assert!(!b.status().pause_requested);
        assert!(a.try_send(1).is_ok());
        assert!(b.try_send(2).is_ok());
        manager.cancel_prepared().unwrap();
        runtime.shutdown();
    }
    #[test]
    fn external_state_writer_after_publication_fails_closed_at_health_gate(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(&actor,&state)],schema(2),4096
        ).unwrap();
        session.migrate_and_activate().unwrap();
        // An external direct VersionedCell caller bypasses Actor
        // admission; the receipt MUST notice the revision changed.
        state.dispatch(|value|{
            let Value::Record(record)=value else{panic!("record")};
            record.insert(1,Value::I64(100));
            Ok(())
        }).unwrap();
        assert_eq!(session.verify_published(),
            Err(LiveReleaseError::Upgrade(UpgradeError::StateConflict)));
        assert!(matches!(
            session.finish(true),
            Err(LiveReleaseError::Upgrade(UpgradeError::StateConflict))
        ));
        assert!(matches!(
            session.finish(false),Err(LiveReleaseError::RollbackConflict)
        ));
        assert!(actor.is_paused());
        assert_eq!(registry.active_ticket().0,2);
        assert_eq!(actor.try_send(2),Err(cel_runtime::SendError::Closed(2)));
        // The coordinator MUST NOT unfreeze a now-mixed release; a
        // supervising operator will close/recover this Actor.
        actor.close();
        runtime.shutdown();
    }
    #[test]
    fn healthy_commit_rejects_unrebound_old_actor_handler_without_resuming(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let route=VersionedActorRoute::spawn(
            &runtime,3,registry.pin(1).unwrap(),
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(route.actor(),&state)],schema(2),4096
        ).unwrap();
        session.migrate_and_activate().unwrap();
        assert!(matches!(
            session.finish_healthy_with_routes(&[&route],&registry),
            Err(LiveReleaseError::Route(ActorRouteError::WrongTargetRelease))
        ));
        assert!(route.actor().is_paused());
        assert_eq!(manager.phase(),ReleasePhase::Migrating);
        assert_eq!(state.version(),2);
        assert_eq!(registry.active_ticket().0,2);
        let paused=session.rollback_unhealthy().unwrap();
        assert_eq!(state.version(),1);
        assert_eq!(registry.active_ticket().0,1);
        assert_eq!(verify_paused_routes(&paused,&[&route],&registry),Ok(()));
        assert!(matches!(paused.resume_all(),Ok(1)));
        assert!(route.actor().try_send(2).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn full_release_session_rebinds_handler_before_healthy_resume(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let previous_calls=Arc::new(AtomicUsize::new(0));
        let old_calls=Arc::clone(&previous_calls);
        let route=VersionedActorRoute::spawn(
            &runtime,4,registry.pin(1).unwrap(),move |_:u64,_|{
                old_calls.fetch_add(1,Ordering::SeqCst);
                ActorDecision::Continue
            }
        ).unwrap();
        let actor_id=route.actor().id();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(route.actor(),&state)],schema(2),4096
        ).unwrap();
        session.migrate_and_activate().unwrap();
        assert!(route.actor().is_paused());
        assert_eq!(route.current_release(),(1,[1;32]));
        let latest_calls=Arc::new(AtomicUsize::new(0));
        let new_calls=Arc::clone(&latest_calls);
        let permit=&session.paused_actors().unwrap()[0];
        let rebind=route.rebind(permit,&registry,[1;32],[2;32],
            move |_:u64,_|{
                new_calls.fetch_add(1,Ordering::SeqCst);
                ActorDecision::Continue
            }).unwrap();
        assert!(route.verifies_active_binding(permit,&registry));
        assert_eq!(session.verify_handler_routes(&[&route],&registry),Ok(()));
        let pauses=session.finish_healthy_with_routes(&[&route],&registry).unwrap();
        assert_eq!(manager.phase(),ReleasePhase::Committed);
        assert!(route.actor().is_paused());
        // The host accepted the new native route after its ABI gate.
        // The old handler receipt is retired only while all are paused.
        drop(rebind);
        assert!(matches!(pauses.resume_all(),Ok(1)));
        assert_eq!(route.actor().id(),actor_id);
        route.actor().try_send(7).unwrap();
        let limit=Instant::now()+Duration::from_secs(3);
        while latest_calls.load(Ordering::SeqCst)!=1{
            assert!(Instant::now()<limit);
            std::thread::yield_now();
        }
        assert_eq!(previous_calls.load(Ordering::SeqCst),0);
        runtime.shutdown();
    }
    #[test]
    fn failed_health_gate_reverts_state_code_and_exact_handler_binding(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let old_calls=Arc::new(AtomicUsize::new(0));
        let old_count=Arc::clone(&old_calls);
        let route=VersionedActorRoute::spawn(
            &runtime,4,registry.pin(1).unwrap(),move |_:u64,_|{
                old_count.fetch_add(1,Ordering::SeqCst);
                ActorDecision::Continue
            }
        ).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(route.actor(),&state)],schema(2),4096
        ).unwrap();
        session.migrate_and_activate().unwrap();
        assert_eq!(session.verify_handler_routes(&[&route],&registry),
            Err(LiveReleaseError::Route(ActorRouteError::WrongTargetRelease)));
        let rebind=route.rebind(
            &session.paused_actors().unwrap()[0],
            &registry,[1;32],[2;32],|_:u64,_|ActorDecision::Stop
        ).unwrap();
        let pauses=session.rollback_unhealthy().unwrap();
        assert_eq!(registry.active_ticket().0,1);
        assert_eq!(state.version(),1);
        assert!(rebind.rollback(&pauses.pauses()[0]).is_ok());
        assert!(route.verifies_active_binding(&pauses.pauses()[0],&registry));
        assert!(matches!(pauses.resume_all(),Ok(1)));
        route.actor().try_send(9).unwrap();
        let limit=Instant::now()+Duration::from_secs(3);
        while old_calls.load(Ordering::SeqCst)!=1{
            assert!(Instant::now()<limit);
            std::thread::yield_now();
        }
        runtime.shutdown();
    }
    #[test]
    fn healthy_commit_keeps_writer_fenced_until_final_paused_actor_resumes(){
        use cel_code_lifetime::RegistryError;
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let route=VersionedActorRoute::spawn(
            &runtime,3,registry.pin(1).unwrap(),
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(route.actor(),&state)],schema(2),4096
        ).unwrap();
        assert!(matches!(registry.activate(1),Err(RegistryError::PublicationBusy)));
        session.migrate_and_activate().unwrap();
        let handler=route.rebind(
            &session.paused_actors().unwrap()[0],
            &registry,[1;32],[2;32],
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let group=session.finish_healthy_with_routes(&[&route],&registry).unwrap();
        assert_eq!(manager.phase(),ReleasePhase::Committed);
        assert!(route.actor().is_paused());
        assert!(matches!(registry.activate(1),
            Err(RegistryError::PublicationBusy)),
            "published but still paused Actors must retain writer ownership");
        assert_eq!(verify_paused_routes(&group,&[&route],&registry),Ok(()));
        drop(handler);
        assert!(matches!(group.resume_all(),Ok(1)));
        drop(registry.activate(1).unwrap());
        assert_eq!(registry.active_ticket().0,1);
        runtime.shutdown();
    }
    #[test]
    fn dropping_published_pause_group_releases_writer_but_keeps_actor_frozen(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let route=VersionedActorRoute::spawn(
            &runtime,3,registry.pin(1).unwrap(),
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(route.actor(),&state)],schema(2),4096
        ).unwrap();
        session.migrate_and_activate().unwrap();
        let handler=route.rebind(
            &session.paused_actors().unwrap()[0],
            &registry,[1;32],[2;32],
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let group=session.finish_healthy_with_routes(&[&route],&registry).unwrap();
        assert!(route.actor().is_paused());
        drop(handler);
        drop(group); // unexpected host exit: fail closed
        assert!(route.actor().is_paused());
        assert!(matches!(route.actor().try_send(4),
            Err(cel_runtime::SendError::Closed(4))));
        // Publisher ownership is not leaked forever. A supervising
        // recovery controller must close/restart the frozen Actor.
        drop(registry.activate(1).unwrap());
        assert!(route.actor().close());
        runtime.shutdown();
    }
    #[test]
    fn healthy_session_migrates_and_resumes_same_actor_identity(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        let original=actor.id();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(&actor,&state)],schema(2),4096
        ).unwrap();
        assert!(session.all_quiescent());
        assert_eq!(session.migrate_and_activate(),Ok(1));
        assert_eq!(registry.active_ticket().0,2);
        assert_eq!(session.verify_published(),Ok(()));
        let pauses=session.finish(true).unwrap();
        assert!(actor.is_paused(),
            "CodeImage activation alone may NOT resume old Actor handlers");
        assert_eq!(manager.phase(),ReleasePhase::Committed);
        assert_eq!(state.version(),2);
        assert_eq!(actor.id(),original);
        // This fixture uses an unchanged host Rust handler. Production
        // must first rebind and verify the native/FFI handler route.
        assert!(matches!(pauses.resume_all(),Ok(1)));
        assert!(actor.try_send(3).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn unhealthy_session_restores_states_and_previous_default_before_resume(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(&actor,&state)],schema(2),4096
        ).unwrap();
        session.migrate_and_activate().unwrap();
        let pauses=session.finish(false).unwrap();
        assert!(actor.is_paused());
        assert_eq!(manager.phase(),ReleasePhase::Aborted);
        assert_eq!(registry.active_ticket().0,1);
        assert_eq!(state.version(),1);
        assert!(matches!(pauses.resume_all(),Ok(1)));
        assert!(actor.try_send(5).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn foreign_writer_cannot_supersede_release_during_state_rollback(){
        use cel_code_lifetime::RegistryError;
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(&actor,&state)],schema(2),4096
        ).unwrap();
        session.migrate_and_activate().unwrap();
        assert_eq!(state.version(),2);
        assert!(matches!(registry.activate(1),
            Err(RegistryError::PublicationBusy)));
        // No outside publisher can move the registry epoch while
        // state receipt rollback and coordinator commit(false) run.
        let group=session.rollback_unhealthy().unwrap();
        assert_eq!(state.version(),1);
        assert_eq!(registry.active_ticket().0,1);
        assert!(matches!(registry.activate(2),
            Err(RegistryError::PublicationBusy)),
            "writer lock must remain held until Actor resume");
        assert!(matches!(group.resume_all(),Ok(1)));
        // commit_using(healthy=false) retires the rejected target as soon
        // as it is unpinned. The rejected v2 therefore no longer exists in
        // the registry, and a later publisher must re-stage it.
        // Reaching Unknown (not PublicationBusy) already proves the writer
        // permit was released only after Actor resume.
        assert!(matches!(registry.activate(2),Err(RegistryError::Unknown)),
            "a rejected CodeImage is retired instead of silently revived");
        registry.stage(image(2)).unwrap();
        drop(registry.activate(2).unwrap());
        assert_eq!(registry.active_ticket().0,2);
        runtime.shutdown();
    }
    #[test]
    fn stale_preflight_fails_before_freezing_actor_and_releases_writer_permit(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let state=cell();
        // A separate coordinator published after our preflight but
        // before we acquired an exclusive writer permit.
        drop(registry.activate(1).unwrap()); // ABA: same image, new epoch
        assert!(matches!(
            PausedReleaseSession::begin(
                &manager,&[(&actor,&state)],schema(2),4096
            ),Err(LiveReleaseError::Upgrade(UpgradeError::ConcurrentActivation))
        ));
        assert!(!actor.status().pause_requested);
        assert_eq!(state.version(),1);
        assert_eq!(registry.active_ticket(),(1,1));
        // Rejection MUST drop the writer permit; it must not block the
        // control plane's next external publication.
        drop(registry.activate(1).unwrap());
        assert_eq!(registry.active_ticket(),(1,2));
        assert!(actor.try_send(5).is_ok());
        manager.cancel_prepared().unwrap();
        runtime.shutdown();
    }
    #[test]
    fn publication_admission_refuses_overlapping_live_sessions_before_pause(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let primary=coordinator(Arc::clone(&registry));
        let secondary=UpgradeCoordinator::new(Arc::clone(&registry));
        secondary.prepare_verified(CodeImage::new(3,[3;32],2,())).unwrap();
        secondary.preflight(3).unwrap();
        let mut runtime=Runtime::new(2,1).unwrap();
        let first=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let second=runtime.spawn(3,|_:u64,_|ActorDecision::Continue).unwrap();
        let first_cell=cell();
        let second_cell=cell();
        let mut session=PausedReleaseSession::begin(
            &primary,&[(&first,&first_cell)],schema(2),4096
        ).unwrap();
        assert!(matches!(
            PausedReleaseSession::begin(
                &secondary,&[(&second,&second_cell)],schema(2),4096
            ),Err(LiveReleaseError::Upgrade(UpgradeError::PublicationBusy))
        ));
        assert!(!second.status().pause_requested,
            "losing coordinator must NOT freeze any Actors");
        assert_eq!(session.cancel_prepared(),Ok(1));
        let mut next=PausedReleaseSession::begin(
            &secondary,&[(&second,&second_cell)],schema(2),4096
        ).unwrap();
        assert!(next.all_quiescent());
        assert_eq!(next.cancel_prepared(),Ok(1));
        assert!(first.try_send(1).is_ok());
        assert!(second.try_send(2).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn pending_native_work_blocks_full_release_until_old_callback_finishes(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let route=VersionedActorRoute::spawn(
            &runtime,3,registry.pin(1).unwrap(),
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let work=route.try_begin_native_work().unwrap();
        assert_eq!(work.release_id(),[1;32]);
        let state=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(route.actor(),&state)],schema(2),4096
        ).unwrap();
        assert!(!session.all_quiescent());
        assert_eq!(session.migrate_and_activate(),
            Err(LiveReleaseError::NotQuiescent));
        assert_eq!((state.version(),registry.active_ticket().0),(1,1));
        work.complete();
        assert!(session.all_quiescent());
        assert_eq!(session.migrate_and_activate(),Ok(1));
        let next=route.rebind(
            &session.paused_actors().unwrap()[0],
            &registry,[1;32],[2;32],
            |_:u64,_|ActorDecision::Continue
        ).unwrap();
        let pauses=session.finish_healthy_with_routes(&[&route],&registry)
            .unwrap();
        drop(next);
        assert!(matches!(pauses.resume_all(),Ok(1)));
        assert!(route.actor().try_send(8).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn session_refuses_migration_while_any_old_handler_is_running(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(2,1).unwrap();
        let first=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let second=runtime.spawn(4,move |_:u64,_|{
            entered_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        second.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let a=cell();
        let b=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(&first,&a),(&second,&b)],schema(2),4096
        ).unwrap();
        assert_eq!(session.migrate_and_activate(),
            Err(LiveReleaseError::NotQuiescent));
        assert_eq!((a.version(),b.version()),(1,1));
        assert_eq!(registry.active_ticket().0,1);
        resume_tx.send(()).unwrap();
        let deadline=Instant::now()+Duration::from_secs(3);
        while !session.all_quiescent(){
            assert!(Instant::now()<deadline);
            std::thread::yield_now();
        }
        assert_eq!(session.migrate_and_activate(),Ok(2));
        let pauses=session.finish(true).unwrap();
        assert!(matches!(pauses.resume_all(),Ok(2)));
        runtime.shutdown();
    }
    #[test]
    fn session_cancel_prepared_unfreezes_every_actor_without_publication(){
        let registry=Arc::new(CodeRegistry::new(image(1),3).unwrap());
        let manager=coordinator(Arc::clone(&registry));
        let mut runtime=Runtime::new(1,1).unwrap();
        let first=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        let second=runtime.spawn(4,|_:u64,_|ActorDecision::Continue).unwrap();
        let a=cell();let b=cell();
        let mut session=PausedReleaseSession::begin(
            &manager,&[(&first,&a),(&second,&b)],schema(2),4096
        ).unwrap();
        assert_eq!(session.cancel_prepared(),Ok(2));
        assert_eq!(manager.phase(),ReleasePhase::Aborted);
        assert_eq!(registry.active_ticket().0,1);
        assert!(first.try_send(1).is_ok());
        assert!(second.try_send(2).is_ok());
        runtime.shutdown();
    }
}
