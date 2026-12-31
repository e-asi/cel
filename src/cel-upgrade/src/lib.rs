//! Actor-boundary shadow-state migration. No suspended continuation is migrated.
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};
use cel_code_lifetime::{CodeImage, CodeRegistry, RegistryError, PublicationPermit};
use cel_runtime::ActorPause;
mod live_release;
pub use live_release::{LiveReleaseError,PausedReleaseSession,PublishedActorBatch};
mod actor_route;
pub use actor_route::{
    VersionedActorRoute,ActorRouteError,HandlerRebindReceipt,
    NativeWorkLease,verify_paused_routes,
};
use cel_schema::{decode, encode, Error as SchemaError, Schema, Value};

const DEFAULT_MAX_PREPARED_BYTES: usize = 64 * 1024 * 1024;

/// Hardware-adaptive batch migration limit (`cores * 256`, clamped `1024..=16_384`),
/// overridable via `CEL_MAX_UPGRADE_BATCH`.
pub fn max_upgrade_batch() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let cores = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4)
            .max(1);
        let default = cores.saturating_mul(256).clamp(1024, 16_384);
        std::env::var("CEL_MAX_UPGRADE_BATCH")
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .map_or(default, |v| v.clamp(1, 1_048_576))
    })
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|err| err.into_inner())
}
/// Guest panic payload destruction is part of native image lifetime.
/// A second unwind while dropping it must not escape the host's
/// HandlerPanicked/MigrationPanicked error boundary.
fn dispose_guest<T>(value:T){
    if let Err(payload)=catch_unwind(AssertUnwindSafe(||drop(value))){
        if let Err(nested)=catch_unwind(AssertUnwindSafe(||drop(payload))){
            // A malicious native destructor may unwind while dropping
            // its OWN panic payload. Leak that nested payload rather
            // than risk a third unwind aborting release maintenance.
            std::mem::forget(nested);
        }
    }
}


#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleasePhase {
    Discovered, Verified, Prepared, Staged, Preflight,
    Active, Migrating, Committed, Aborted,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeError {
    Schema(SchemaError),
    WrongVersion,
    InvalidPhase,
    UnknownVersion,
    DuplicateVersion,
    RetentionLimit,
    ConcurrentActivation,
    PublicationBusy,
    PublicationEpochExhausted,
    StateConflict,
    RevisionExhausted,
    MigrationRejected,
    HandlerPanicked,
    MigrationPanicked,
}
impl From<SchemaError> for UpgradeError {
    fn from(e: SchemaError) -> Self { Self::Schema(e) }
}

pub struct UpgradeCoordinator {
    registry: Arc<CodeRegistry>,
    phase: Mutex<ReleasePhase>,
    target: Mutex<Option<u64>>,
    // Stage and pin atomically: a concurrent registry reclaim cannot
    // remove the prepared image during preflight.
    staged: Mutex<Option<Arc<CodeImage>>>,
    baseline_epoch:Mutex<Option<u64>>,
    published_epoch:Mutex<Option<u64>>,
    // Pin the former default until commit/rollback; registry.reclaim()
    // must not unload its native image during a pending migration.
    previous: Mutex<Option<Arc<CodeImage>>>,
}
impl UpgradeCoordinator {
    pub fn new(registry: Arc<CodeRegistry>) -> Self {
        Self { registry, phase: Mutex::new(ReleasePhase::Discovered),
            target: Mutex::new(None), staged:Mutex::new(None),
            baseline_epoch:Mutex::new(None),published_epoch:Mutex::new(None),
            previous: Mutex::new(None) }
    }
    pub fn phase(&self) -> ReleasePhase { *lock(&self.phase) }
    /// Return the pinned image belonging to this coordinator's
    /// current, fully-preflighted transaction. The version and
    /// baseline publication epoch are checked again by activate().
    /// This is a native keepalive pin, NOT an arbitrary executable
    /// callback or a signed-bundle verifier.
    pub fn preflight_image(&self)->Result<Arc<CodeImage>,UpgradeError>{
        let phase=lock(&self.phase);
        if *phase!=ReleasePhase::Preflight{
            return Err(UpgradeError::InvalidPhase);
        }
        let version=lock(&self.target).as_ref().copied()
            .ok_or(UpgradeError::UnknownVersion)?;
        let image=lock(&self.staged).as_ref().cloned()
            .ok_or(UpgradeError::UnknownVersion)?;
        if image.version!=version{
            return Err(UpgradeError::WrongVersion);
        }
        drop(phase);
        Ok(image)
    }
    /// Verification of signed input MUST be performed by the ARB verifier
    /// prior to calling this function; this does not itself verify a package.
    pub fn prepare_verified(&self, image: CodeImage) -> Result<(), UpgradeError> {
        let mut phase = lock(&self.phase);
        if !matches!(*phase, ReleasePhase::Discovered | ReleasePhase::Committed | ReleasePhase::Aborted) {
            drop(phase);
            dispose_guest(image);
            return Err(UpgradeError::InvalidPhase);
        }
        let version = image.version;
        let pin=match self.registry.try_stage_pinned(image){
            Ok(pin)=>pin,
            Err((err,rejected))=>{
            // Failure destroys an unadmitted native CodeImage. Its
            // keepalive may call back into this coordinator; drop only
            // AFTER releasing the phase mutex, leaving phase unchanged.
            drop(phase);
            dispose_guest(rejected);
            return Err(match err{
                RegistryError::Duplicate => UpgradeError::DuplicateVersion,
                RegistryError::RetentionLimit => UpgradeError::RetentionLimit,
                RegistryError::Unknown => UpgradeError::UnknownVersion,
                RegistryError::ActiveChanged => UpgradeError::ConcurrentActivation,
                RegistryError::EpochExhausted => UpgradeError::PublicationEpochExhausted,
                RegistryError::PublicationBusy => UpgradeError::PublicationBusy,
            });
            }
        };
        *lock(&self.staged)=Some(pin);
        *lock(&self.target) = Some(version);
        *phase = ReleasePhase::Prepared;
        Ok(())
    }
    pub fn preflight(&self, version: u64) -> Result<(), UpgradeError> {
        let mut phase = lock(&self.phase);
        if *phase != ReleasePhase::Prepared { return Err(UpgradeError::InvalidPhase); }
        // Only the image staged by this coordinator can be selected.
        if *lock(&self.target) != Some(version) {
            return Err(UpgradeError::WrongVersion);
        }
        if lock(&self.staged).as_ref().map(|pin|pin.version)!=Some(version){
            return Err(UpgradeError::UnknownVersion);
        }
        // Freeze the expected baseline at preflight. Do not let an
        // external publisher change default before activate and then
        // silently become our rollback target.
        let (baseline,epoch)=self.registry.snapshot_active();
        // New activation is forward-only. A failed health check has its
        // own rollback transaction; staging an older release as "new"
        // must not bypass ActorStore's monotonic CodeImage boundary.
        if version<=baseline.version{
            drop(phase);
            dispose_guest(baseline);
            return Err(UpgradeError::WrongVersion);
        }
        let same_release={
            let staged=lock(&self.staged);
            staged.as_ref().is_some_and(|image|
                image.release_id==baseline.release_id
            )
        };
        if same_release{
            drop(phase);
            dispose_guest(baseline);
            return Err(UpgradeError::WrongVersion);
        }
        *lock(&self.previous)=Some(baseline);
        *lock(&self.baseline_epoch)=Some(epoch);
        *phase = ReleasePhase::Preflight;
        Ok(())
    }
    /// Recheck a preflight baseline AFTER winning the exclusive writer
    /// fence, BEFORE stopping ingress to any Actor. A foreign default
    /// change between preflight and begin must fail without freezing
    /// unrelated Actors or preparing their state.
    pub fn verify_preflight_publication(
        &self,permit:&PublicationPermit<'_>
    )->Result<(),UpgradeError>{
        if !permit.belongs_to(&self.registry){
            return Err(UpgradeError::ConcurrentActivation);
        }
        let phase=lock(&self.phase);
        if *phase!=ReleasePhase::Preflight{
            return Err(UpgradeError::InvalidPhase);
        }
        let baseline=lock(&self.previous);
        let previous=baseline.as_ref().ok_or(UpgradeError::UnknownVersion)?;
        let epoch=(*lock(&self.baseline_epoch))
            .ok_or(UpgradeError::UnknownVersion)?;
        if self.registry.active_ticket()!=(previous.version,epoch){
            return Err(UpgradeError::ConcurrentActivation);
        }
        Ok(())
    }
    pub fn acquire_publication(&self)->Result<PublicationPermit<'_>,UpgradeError>{
        self.registry.try_publication_permit().map_err(|error|match error{
            RegistryError::PublicationBusy=>UpgradeError::PublicationBusy,
            _=>UpgradeError::ConcurrentActivation,
        })
    }
    pub fn activate(&self) -> Result<Arc<CodeImage>, UpgradeError> {
        self.activate_using(|previous,epoch,target|
            self.registry.activate_if_snapshot(previous,epoch,target))
    }
    /// A long-lived release session must use the exact same registry
    /// permit for activation and rollback while it holds Actor pauses.
    pub fn activate_permitted(
        &self,permit:&PublicationPermit<'_>
    )->Result<Arc<CodeImage>,UpgradeError>{
        if !permit.belongs_to(&self.registry){
            return Err(UpgradeError::ConcurrentActivation);
        }
        self.activate_using(|previous,epoch,target|
            permit.activate_if_snapshot(previous,epoch,target))
    }
    fn activate_using(
        &self,publish:impl FnOnce(u64,u64,u64)
            ->Result<(Arc<CodeImage>,u64),RegistryError>
    )->Result<Arc<CodeImage>,UpgradeError>{
        let mut phase = lock(&self.phase);
        if *phase != ReleasePhase::Preflight { return Err(UpgradeError::InvalidPhase); }
        let version = (*lock(&self.target)).ok_or(UpgradeError::UnknownVersion)?;
        let expected=lock(&self.previous).as_ref()
            .cloned().ok_or(UpgradeError::UnknownVersion)?;
        let epoch=(*lock(&self.baseline_epoch))
            .ok_or(UpgradeError::UnknownVersion)?;
        let (current,new_epoch)=publish(
            expected.version,epoch,version
        ).map_err(|err| match err{
            RegistryError::ActiveChanged=>UpgradeError::ConcurrentActivation,
            RegistryError::EpochExhausted=>UpgradeError::PublicationEpochExhausted,
            RegistryError::PublicationBusy=>UpgradeError::PublicationBusy,
            _=>UpgradeError::UnknownVersion,
        })?;
        *lock(&self.published_epoch)=Some(new_epoch);
        *phase = ReleasePhase::Active;
        Ok(current)
    }
    /// Cancel a staged image before default publication. Safe even if a
    /// concurrent external publisher advanced the default after preflight.
    /// Neither prior nor staged native image may unload inside phase locks.
    pub fn cancel_prepared(&self)->Result<(),UpgradeError>{
        let mut phase=lock(&self.phase);
        if !matches!(*phase,ReleasePhase::Prepared|ReleasePhase::Preflight){
            return Err(UpgradeError::InvalidPhase);
        }
        let target=lock(&self.target).take();
        let baseline=lock(&self.previous).take();
        let pin=lock(&self.staged).take();
        *lock(&self.baseline_epoch)=None;
        *lock(&self.published_epoch)=None;
        *phase=ReleasePhase::Aborted;
        drop(phase);
        dispose_guest(pin);
        dispose_guest(baseline);
        if let Some(version)=target {
            self.registry.retire_if_unpinned(version);
        }
        Ok(())
    }
    /// Give up this coordinator's ownership after a different publisher
    /// changed the active (version, epoch) publication ticket. This does
    /// NOT restore Actor states or undo external side effects: an operator
    /// must separately reconcile Actors migrated by the abandoned release.
    /// Refuses abandonment while this coordinator is still the publisher,
    /// because its normal health-gated commit(false) must perform rollback.
    pub fn abandon_superseded(&self)->Result<(),UpgradeError>{
        let mut phase=lock(&self.phase);
        if !matches!(*phase,ReleasePhase::Active|ReleasePhase::Migrating){
            return Err(UpgradeError::InvalidPhase);
        }
        let target=(*lock(&self.target)).ok_or(UpgradeError::UnknownVersion)?;
        let epoch=(*lock(&self.published_epoch))
            .ok_or(UpgradeError::UnknownVersion)?;
        if self.registry.active_ticket()==(target,epoch){
            return Err(UpgradeError::StateConflict);
        }
        // No native destructor may run under the coordinator mutexes:
        // the image guards are moved out before changing the phase.
        let old=lock(&self.previous).take();
        let staged=lock(&self.staged).take();
        *lock(&self.target)=None;
        *lock(&self.baseline_epoch)=None;
        *lock(&self.published_epoch)=None;
        *phase=ReleasePhase::Aborted;
        drop(phase);
        dispose_guest(staged);
        dispose_guest(old);
        self.registry.retire_if_unpinned(target);
        Ok(())
    }
    pub fn start_migration(&self) -> Result<(), UpgradeError> {
        let mut phase = lock(&self.phase);
        if *phase != ReleasePhase::Active { return Err(UpgradeError::InvalidPhase); }
        *phase = ReleasePhase::Migrating;
        Ok(())
    }
    /// Only the registry's DEFAULT native image is rolled back when the
    /// health gate fails. Actors already migrated to the newer image are
    /// NOT automatically rolled back; callers must coordinate their own
    /// shadow-state migration barrier before declaring a release healthy.
    /// External side effects are never rolled back by this method.
    /// Validate the exact (release version, publication epoch) this
    /// coordinator activated, BEFORE a caller attempts to roll back
    /// any Actor states. Refuse state rollback if another publisher
    /// has already superseded our release.
    ///
    /// This preflight is NOT an exclusive cross-component lock:
    /// external registry writers must still be fenced across state
    /// rollback and commit(false), otherwise a later race can fail
    /// closed with the Actor group still paused.
    pub fn verify_rollback_publication(&self)->Result<(),UpgradeError>{
        let phase=lock(&self.phase);
        if *phase!=ReleasePhase::Migrating{
            return Err(UpgradeError::InvalidPhase);
        }
        let target=(*lock(&self.target))
            .ok_or(UpgradeError::UnknownVersion)?;
        let epoch=(*lock(&self.published_epoch))
            .ok_or(UpgradeError::UnknownVersion)?;
        if self.registry.active_ticket()!=(target,epoch){
            return Err(UpgradeError::ConcurrentActivation);
        }
        Ok(())
    }
    pub fn commit(&self, healthy: bool) -> Result<(), UpgradeError> {
        self.commit_using(healthy,|target,epoch,previous|
            self.registry.activate_if_snapshot(target,epoch,previous))
    }
    pub fn commit_permitted(
        &self,healthy:bool,permit:&PublicationPermit<'_>
    )->Result<(),UpgradeError>{
        if !permit.belongs_to(&self.registry){
            return Err(UpgradeError::ConcurrentActivation);
        }
        self.commit_using(healthy,|target,epoch,previous|
            permit.activate_if_snapshot(target,epoch,previous))
    }
    fn commit_using(
        &self,healthy:bool,
        restore:impl FnOnce(u64,u64,u64)
            ->Result<(Arc<CodeImage>,u64),RegistryError>
    )->Result<(),UpgradeError>{
        let mut phase = lock(&self.phase);
        if *phase != ReleasePhase::Migrating { return Err(UpgradeError::InvalidPhase); }
        // A successful health gate may only commit the release that
        // this coordinator actually published. Do not report success
        // after another publisher advanced the active image/epoch.
        if healthy {
            let target=(*lock(&self.target)).ok_or(UpgradeError::UnknownVersion)?;
            let epoch=(*lock(&self.published_epoch))
                .ok_or(UpgradeError::UnknownVersion)?;
            if self.registry.active_ticket()!=(target,epoch){
                return Err(UpgradeError::ConcurrentActivation);
            }
        }
        let rejected = if !healthy {
            let old = lock(&self.previous);
            let previous = old.as_ref().ok_or(UpgradeError::UnknownVersion)?;
            let target = (*lock(&self.target)).ok_or(UpgradeError::UnknownVersion)?;
            let epoch=(*lock(&self.published_epoch))
                .ok_or(UpgradeError::UnknownVersion)?;
            restore(target,epoch,previous.version)
                .map_err(|err| match err{
                    RegistryError::ActiveChanged=>UpgradeError::ConcurrentActivation,
                    RegistryError::EpochExhausted=>UpgradeError::PublicationEpochExhausted,
                    RegistryError::PublicationBusy=>UpgradeError::PublicationBusy,
                    _=>UpgradeError::UnknownVersion,
                })?;
            Some(target)
        }else{None};
        // Retain the former native image as a local guard across the
        // publication update. Do not run its last destructor while
        // either the coordinator phase or previous-image mutex is held.
        let former=lock(&self.previous).take();
        let staged=lock(&self.staged).take();
        *lock(&self.target) = None;
        *lock(&self.baseline_epoch)=None;
        *lock(&self.published_epoch)=None;
        *phase = if healthy { ReleasePhase::Committed } else { ReleasePhase::Aborted };
        drop(phase);
        dispose_guest(former);
        dispose_guest(staged);
        // A rejected CodeImage may own DLL unload callbacks that reenter
        // the coordinator; never drop them under its phase mutex.
        // If an Actor/continuation still pins the rejected image, keep
        // it registered until an explicit later reclaim.
        if let Some(target)=rejected{
            self.registry.retire_if_unpinned(target);
        }
        Ok(())
    }
}

struct Inner {
    code: Arc<CodeImage>,
    schema: Schema,
    state: Value,
    // Every successful state turn or migration gets a unique revision.
    revision: u64,
}

/// A single serial mutation boundary. Mutex serializes dispatch and migrate.
/// State is canonical data, never an untyped old-version native State*.
/// An opaque snapshot remains owned by one particular Actor cell.
/// Pinned CodeImage and schema are retained until the checkpoint drops.
#[derive(Clone)]
pub struct StateCheckpoint {
    owner: Arc<()>,
    code: Arc<CodeImage>,
    schema: Schema,
    state: Value,
    revision: u64,
}
impl StateCheckpoint {
    pub fn version(&self) -> u64 { self.code.version }
    pub fn revision(&self) -> u64 { self.revision }
}
pub struct VersionedCell {
    inner: Mutex<Inner>,
    // Pointer-unique within this process: cannot apply another Actor's
    // state checkpoint even when type/version/revision happen to match.
    identity: Arc<()>,
}
impl VersionedCell {
    pub fn new(code: Arc<CodeImage>, schema: Schema, state: Value) -> Result<Self, UpgradeError> {
        if code.state_schema != schema.version { return Err(UpgradeError::WrongVersion); }
        // Host state always has a materialized canonical representation:
        // optional defaults must not remain logically absent in RAM.
        let state=schema.materialize(&state)?;
        Ok(Self {
            inner: Mutex::new(Inner { code, schema, state, revision: 0 }),
            identity: Arc::new(()),
        })
    }
    pub fn snapshot(&self) -> Result<(u64, Vec<u8>), UpgradeError> {
        // Clone canonical state while holding the Actor mutex, but do
        // potentially costly recursive wire encoding OUTSIDE the lock.
        // Version and data are captured in the same critical section.
        let (version,value)={
            let inner=lock(&self.inner);
            (inner.code.version,inner.state.clone())
        };
        Ok((version,encode(&value)?))
    }
    pub fn version(&self) -> u64 { lock(&self.inner).code.version }
    pub fn revision(&self) -> u64 { lock(&self.inner).revision }
    /// Snapshot only at a serialized Actor boundary. The pinned native
    /// image survives staging/activation/reclaim until the snapshot drops.
    pub fn checkpoint(&self) -> StateCheckpoint {
        let inner = lock(&self.inner);
        StateCheckpoint {
            owner: Arc::clone(&self.identity),
            code: Arc::clone(&inner.code),
            schema: inner.schema.clone(),
            state: inner.state.clone(),
            revision: inner.revision,
        }
    }
    /// Undo exactly ONE upgrade transition, and only if no handler or
    /// later migration has changed the state since. This prevents a
    /// failed release health gate from erasing newer Actor messages.
    /// External I/O is NOT undone; orchestrators must quarantine
    /// messaging and coordinate release rollback independently.
    pub fn restore_after_upgrade(
        &self, snapshot: StateCheckpoint, upgraded_version: u64,
    ) -> Result<(), UpgradeError> {
        if !Arc::ptr_eq(&self.identity, &snapshot.owner) {
            return Err(UpgradeError::StateConflict);
        }
        let mut inner = lock(&self.inner);
        if upgraded_version == snapshot.code.version ||
           inner.code.version != upgraded_version ||
           inner.revision != snapshot.revision.checked_add(1)
               .ok_or(UpgradeError::RevisionExhausted)? {
            return Err(UpgradeError::StateConflict);
        }
        if inner.revision == u64::MAX { return Err(UpgradeError::RevisionExhausted); }
        snapshot.schema.validate(&snapshot.state)?;
        if snapshot.code.state_schema != snapshot.schema.version {
            return Err(UpgradeError::WrongVersion);
        }
        let old_code = std::mem::replace(&mut inner.code, snapshot.code);
        let old_state = std::mem::replace(&mut inner.state, snapshot.state);
        inner.schema = snapshot.schema;
        inner.revision += 1;
        drop(inner);
        // Neither guest release nor user payload destructor may run under
        // the Actor state mutex (native code can re-enter the host).
        drop(old_state);
        drop(old_code);
        Ok(())
    }

    /// Handler reads/modifies a detached shadow copy. A failing handler cannot
    /// leave partially modified state, but irreversible I/O side effects are
    /// the caller's responsibility. No async/await inside this lock.
    pub fn dispatch<R, F>(&self, handler: F) -> Result<R, UpgradeError>
    where F: FnOnce(&mut Value) -> Result<R, UpgradeError> {
        let mut inner = lock(&self.inner);
        if inner.revision == u64::MAX { return Err(UpgradeError::RevisionExhausted); }
        // Keep guest code resident across execution, including any guest
        // panic payload or rejected shadow-state cleanup.
        let pin = Arc::clone(&inner.code);
        let mut next = inner.state.clone();
        let outcome = catch_unwind(AssertUnwindSafe(|| handler(&mut next)));
        let result = match outcome {
            Err(payload) => {
                drop(inner);
                drop(next);
                // Panic payload destructors may call cell APIs and must never
                // execute under the Actor state mutex.
                dispose_guest(payload);
                dispose_guest(pin);
                return Err(UpgradeError::HandlerPanicked);
            }
            Ok(Err(error)) => {
                drop(inner);
                drop(next);
                dispose_guest(pin);
                return Err(error);
            }
            Ok(Ok(result)) => result,
        };
        if let Err(error)=inner.schema.validate(&next) {
            drop(inner);
            drop(next);
            dispose_guest(result);
            dispose_guest(pin);
            return Err(UpgradeError::Schema(error));
        }
        // Publish a complete shadow value only after validation.
        let previous=std::mem::replace(&mut inner.state,next);
        inner.revision+=1;
        drop(inner);
        drop(previous);
        dispose_guest(pin);
        Ok(result)
    }

    /// Optional optimistic Actor turn. Unlike dispatch(), user code
    /// executes without the Actor state lock and may safely query its
    /// own version/checkpoint; the tradeoff is StateConflict if another
    /// handler or migration published an updated revision first.
    ///
    /// This method NEVER retries side-effecting user code. Only use it
    /// when the caller understands that external effects are not undone.
    /// The original CodeImage remains pinned across the callback.
    pub fn dispatch_optimistic<R,F>(&self,handler:F)->Result<R,UpgradeError>
    where F:FnOnce(&mut Value)->Result<R,UpgradeError>{
        let original=self.checkpoint();
        if original.revision==u64::MAX{
            return Err(UpgradeError::RevisionExhausted);
        }
        let mut next=original.state.clone();
        let outcome=catch_unwind(AssertUnwindSafe(||handler(&mut next)));
        let value=match outcome{
            Err(payload)=>{
                drop(next);
                dispose_guest(payload);
                return Err(UpgradeError::HandlerPanicked);
            }
            Ok(Err(error))=>return Err(error),
            Ok(Ok(value))=>value,
        };
        original.schema.validate(&next)?;
        let mut inner=lock(&self.inner);
        if inner.revision!=original.revision||
           inner.code.version!=original.code.version||
           inner.code.release_id!=original.code.release_id||
           inner.schema!=original.schema{
            drop(inner);
            drop(value); // User Drop callbacks cannot execute under cell lock.
            return Err(UpgradeError::StateConflict);
        }
        let old=std::mem::replace(&mut inner.state,next);
        inner.revision+=1;
        drop(inner);
        dispose_guest(old);
        Ok(value)
    }

    /// Adapter may be user-supplied but must be side-effect-free. Panics are
    /// rejected without modifying state/version; SIGSEGV is not isolated.
    /// Compute the new state outside the Actor mutex. A user converter may
    /// inspect this cell, so running it under the mutex could self-deadlock.
    /// The original revision is checked again at the commit boundary: if a
    /// handler changed the state in the meantime, no update is published.
    /// Converters must still be side-effect-free: external effects cannot
    /// be rolled back after a StateConflict or panic.
    pub fn migrate<F>(&self, target: Arc<CodeImage>, schema: Schema, converter: F)
        -> Result<(), UpgradeError>
    where F: FnOnce(&Value) -> Result<Value, UpgradeError> {
        let old=self.checkpoint();
        if target.version == old.code.version {
            return if target.release_id == old.code.release_id && schema == old.schema {
                Ok(())
            }else{
                Err(UpgradeError::WrongVersion)
            };
        }
        if schema.version != target.state_schema || schema.type_id != old.schema.type_id {
            return Err(UpgradeError::WrongVersion);
        }
        if old.revision==u64::MAX {return Err(UpgradeError::RevisionExhausted);}
        let canonical=decode(&encode(&old.state)?)?;
        let new_value=match catch_unwind(AssertUnwindSafe(||converter(&canonical))){
            Ok(value)=>value?,
            Err(payload)=>{
                dispose_guest(payload);
                return Err(UpgradeError::MigrationPanicked);
            }
        };
        schema.validate(&new_value)?;
        // No user-provided code executes while the Actor mutex is held.
        let mut inner=lock(&self.inner);
        if inner.revision!=old.revision ||
            inner.code.version!=old.code.version ||
            inner.code.release_id!=old.code.release_id ||
            inner.schema!=old.schema {
            return Err(UpgradeError::StateConflict);
        }
        let old_code=std::mem::replace(&mut inner.code,target);
        let old_state=std::mem::replace(&mut inner.state,new_value);
        inner.schema=schema;
        inner.revision+=1;
        drop(inner);
        // Drop old native image and captured state only after unlocking.
        drop(old_state);
        drop(old_code);
        Ok(())
    }

    pub fn migrate_additive(&self, target: Arc<CodeImage>, schema: Schema)
        -> Result<(), UpgradeError> {
        {
            // Preserve the public no-op contract for exactly the same
            // release and schema, without creating a new revision.
            let inner=lock(&self.inner);
            if schema.type_id!=inner.schema.type_id ||
                schema.version!=target.state_schema{
                return Err(UpgradeError::WrongVersion);
            }
            if target.version==inner.code.version{
                return if target.release_id==inner.code.release_id &&
                    schema==inner.schema {Ok(())}
                    else{Err(UpgradeError::WrongVersion)};
            }
        }
        // Share the same optimistic prepare/validate/commit path used
        // by multi-Actor migration. Large schema/value adaptation is
        // no longer done while holding the Actor's state mutex.
        migrate_additive_batch(&[self],target,schema).map(|_|())
    }
}

/// Restore a complete collection of one-step Actor checkpoints.
/// No Actor is modified if any actor has processed a new message since
/// migration, if the checkpoint came from another Actor, or if different
/// new release identities are mixed in one batch.
///
/// Callers must stop new message admission while obtaining snapshots and
/// coordinate CodeRegistry default publication separately. This restores
/// in-process canonical state only; external effects are not reversible.
pub fn restore_batch_after_upgrade(
    entries:&[(&VersionedCell,&StateCheckpoint)], upgraded_version:u64,
)->Result<usize,UpgradeError>{
    restore_batch_checked_release(entries,upgraded_version,None)
}
/// The receipt-aware path additionally fences the exact target
/// release ID under ALL Actor locks. Version numbers alone cannot
/// disambiguate two distinct CodeImages that share a version.
fn restore_batch_checked_release(
    entries:&[(&VersionedCell,&StateCheckpoint)],
    upgraded_version:u64,required_release:Option<[u8;32]>,
)->Result<usize,UpgradeError>{
    if entries.len()>max_upgrade_batch(){return Err(UpgradeError::MigrationRejected);}
    if entries.is_empty(){return Ok(0);}
    let mut seen=HashSet::with_capacity(entries.len());
    let mut candidates=Vec::with_capacity(entries.len());
    for (cell,snapshot) in entries {
        let id=(*cell as *const VersionedCell) as usize;
        if !seen.insert(id)||!Arc::ptr_eq(&cell.identity,&snapshot.owner){
            return Err(UpgradeError::StateConflict);
        }
        if snapshot.code.version==upgraded_version ||
            snapshot.code.state_schema!=snapshot.schema.version {
            return Err(UpgradeError::WrongVersion);
        }
        snapshot.schema.validate(&snapshot.state)?;
        candidates.push(Some((
            Arc::clone(&snapshot.code),snapshot.schema.clone(),
            snapshot.state.clone()
        )));
    }
    let mut order:Vec<usize>=(0..entries.len()).collect();
    order.sort_unstable_by_key(|&i|
        entries[i].0 as *const VersionedCell as usize);
    let mut guards=Vec::with_capacity(entries.len());
    for index in order{
        guards.push((index,lock(&entries[index].0.inner)));
    }
    // All checks happen BEFORE the first commit. Revision is a
    // one-use CAS fence; a subsequent handler makes rollback conflict.
    let mut current_release=None;
    for (index,inner) in &guards {
        let checkpoint=entries[*index].1;
        let expected=checkpoint.revision.checked_add(1)
            .ok_or(UpgradeError::RevisionExhausted)?;
        if inner.revision==u64::MAX {
            return Err(UpgradeError::RevisionExhausted);
        }
        if inner.revision!=expected||
            inner.code.version!=upgraded_version||
            required_release.is_some_and(|id|inner.code.release_id!=id)||
            inner.schema.type_id!=checkpoint.schema.type_id{
            return Err(UpgradeError::StateConflict);
        }
        match current_release {
            None=>current_release=Some(inner.code.release_id),
            Some(release) if release!=inner.code.release_id=>
                return Err(UpgradeError::StateConflict),
            _=>{}
        }
    }
    let mut retired=Vec::with_capacity(entries.len());
    for (index,inner) in &mut guards {
        let (prior_code,prior_schema,prior_state)=
            candidates[*index].take().expect("candidate checked once");
        let old_code=std::mem::replace(&mut inner.code,prior_code);
        let old_state=std::mem::replace(&mut inner.state,prior_state);
        inner.schema=prior_schema;
        inner.revision+=1;
        retired.push((old_code,old_state));
    }
    drop(guards);
    dispose_guest(retired); // Release native DLL handles outside Actor locks.
    Ok(entries.len())
}

/// Holds the EXACT checkpoints captured by the successful multi-Actor
/// migration's CAS-protected prepare/commit operation. The caller need
/// not guess when to snapshot or race with a concurrent Actor turn.
///
/// Rollback is allowed only while EACH Actor is still at the published
/// target release and expected revision; otherwise nothing is changed.
/// This cannot rollback external I/O or native side effects.
pub struct BatchMigrationReceipt{
    previous:Vec<StateCheckpoint>,
    target_version:u64,
    target_release_id:[u8;32],
}
impl BatchMigrationReceipt{
    pub fn len(&self)->usize{self.previous.len()}
    pub fn is_empty(&self)->bool{self.previous.is_empty()}
    pub fn target_version(&self)->u64{self.target_version}
    pub fn target_release_id(&self)->[u8;32]{self.target_release_id}
    /// Verify that every migrated Actor is STILL at the exact
    /// revision and release from this receipt, without changing state.
    /// This is a snapshot gate before enabling new message ingress,
    /// NOT a reservation: callers must keep Actors quiescent until
    /// they publish the new CodeImage and reopen routing.
    pub fn verify_published(&self,cells:&[&VersionedCell])
        ->Result<(),UpgradeError>{
        if cells.len()!=self.previous.len(){
            return Err(UpgradeError::StateConflict);
        }
        if cells.is_empty(){return Ok(());}
        let mut seen=HashSet::with_capacity(cells.len());
        for (cell,checkpoint) in cells.iter().zip(&self.previous){
            let ptr=*cell as *const VersionedCell as usize;
            if !seen.insert(ptr)||
               !Arc::ptr_eq(&cell.identity,&checkpoint.owner){
                return Err(UpgradeError::StateConflict);
            }
        }
        let mut order=(0..cells.len()).collect::<Vec<_>>();
        order.sort_unstable_by_key(|&idx|
            cells[idx] as *const VersionedCell as usize
        );
        let mut guards=Vec::with_capacity(cells.len());
        for index in order{
            guards.push((index,lock(&cells[index].inner)));
        }
        for (index,inner) in &guards{
            let checkpoint=&self.previous[*index];
            let expected=checkpoint.revision.checked_add(1)
                .ok_or(UpgradeError::RevisionExhausted)?;
            if inner.revision!=expected||
               inner.code.version!=self.target_version||
               inner.code.release_id!=self.target_release_id||
               inner.schema.type_id!=checkpoint.schema.type_id{
                return Err(UpgradeError::StateConflict);
            }
        }
        Ok(())
    }
    /// Performs a one-use, all-or-nothing compare-and-restore of the
    /// supplied Actors, in the SAME order used for migration.
    /// A duplicate/missing/reordered Actor fails before committing.
    pub fn rollback(&self,cells:&[&VersionedCell])->Result<usize,UpgradeError>{
        if cells.len()!=self.previous.len(){
            return Err(UpgradeError::StateConflict);
        }
        let entries=cells.iter().copied().zip(self.previous.iter())
            .collect::<Vec<_>>();
        restore_batch_checked_release(
            &entries,self.target_version,Some(self.target_release_id)
        )
    }
}
/// Optimistically prepare additive migrations for multiple Actors, then
/// publish ALL their new states under deterministically ordered state locks.
/// No user converter is run under a collection of Actor locks.
///
/// The method is process-local; a distributed release still requires its
/// own release/replication protocol. Concurrent message turns may cause a
/// StateConflict (nothing is committed), and all native images remain
/// pinned until outside the state locks.
pub fn migrate_additive_batch(
    cells:&[&VersionedCell],target:Arc<CodeImage>,schema:Schema,
)->Result<usize,UpgradeError>{
    // Bound temporary candidate serialization across many Actors.
    migrate_additive_batch_bounded(cells,target,schema,DEFAULT_MAX_PREPARED_BYTES)
}

/// Require explicit, live quiescence capabilities before migrating
/// states associated with a homogeneous group of Actors.
///
/// An `ActorPause<M>` is issued while the runtime closes new ingress;
/// the capability becomes quiescent only AFTER its queued turns finish.
/// The release
/// coordinator MUST keep the capabilities alive through its schema,
/// ABI and health checks and resume each Actor ONLY after publishing the
/// new CodeImage. A caller still owns the mapping from Actor to its
/// VersionedCell: this function does not infer identities or migrate
/// in-flight native/async callbacks.
///
/// No migration begins if even one Actor has not drained, has stopped
/// or has lost its pause epoch. This prevents partial publication on
/// basic Actor-safepoint failure. State migration itself uses the
/// existing all-cell compare-and-swap transaction.
pub fn migrate_additive_paused_batch_bounded<M:Send+'static>(
    entries:&[(&ActorPause<M>,&VersionedCell)],
    target:Arc<CodeImage>,schema:Schema,max_prepared_bytes:usize,
)->Result<BatchMigrationReceipt,UpgradeError>{
    if entries.len()>max_upgrade_batch(){
        return Err(UpgradeError::MigrationRejected);
    }
    if entries.iter().any(|(pause,_)|!pause.is_quiescent()){
        return Err(UpgradeError::StateConflict);
    }
    // ActorId values are only unique WITHIN one Runtime. Paused
    // Actors may come from multiple Runtime instances; compare the
    // underlying mailbox identity instead of slot/generation numbers.
    let mut unique=std::collections::HashSet::with_capacity(entries.len());
    for (pause,_) in entries{
        if !unique.insert(pause.target_identity()){
            return Err(UpgradeError::StateConflict);
        }
    }
    let cells=entries.iter().map(|(_,cell)|*cell).collect::<Vec<_>>();
    migrate_additive_batch_checkpointed_bounded(
        &cells,target,schema,max_prepared_bytes
    )
}
/// Default 64MiB state-preparation budget variant of the paused
/// multi-Actor batch migration API.
pub fn migrate_additive_paused_batch<M:Send+'static>(
    entries:&[(&ActorPause<M>,&VersionedCell)],
    target:Arc<CodeImage>,schema:Schema,
)->Result<BatchMigrationReceipt,UpgradeError>{
    migrate_additive_paused_batch_bounded(
        entries,target,schema,DEFAULT_MAX_PREPARED_BYTES
    )
}
/// Convenient default-bounded migration returning its exact old
/// checkpoints for a later all-or-nothing health-gate rollback.
/// The receipt retains old CodeImages until the caller releases it.
pub fn migrate_additive_batch_checkpointed(
    cells:&[&VersionedCell],target:Arc<CodeImage>,schema:Schema,
)->Result<BatchMigrationReceipt,UpgradeError>{
    migrate_additive_batch_checkpointed_bounded(
        cells,target,schema,DEFAULT_MAX_PREPARED_BYTES
    )
}
/// Like migrate_additive_batch, with a caller-specified upper bound on
/// the total canonical byte size of prepared replacement Actor states.
/// All candidates are rejected before publication if the budget is
/// exceeded; callers may partition workloads into smaller batches.
pub fn migrate_additive_batch_bounded(
    cells:&[&VersionedCell],target:Arc<CodeImage>,schema:Schema,
    max_prepared_bytes:usize,
)->Result<usize,UpgradeError>{
    migrate_additive_batch_checkpointed_bounded(
        cells,target,schema,max_prepared_bytes
    ).map(|receipt|receipt.len())
}
/// Prepares and CAS-commits a bounded additive migration, returning
/// exact OLD checkpoints that can be rolled back only if the upgraded
/// release and every revision remain unchanged. Empty batches return
/// an empty receipt. No native callback is run under Actor locks.
pub fn migrate_additive_batch_checkpointed_bounded(
    cells:&[&VersionedCell],target:Arc<CodeImage>,schema:Schema,
    max_prepared_bytes:usize,
)->Result<BatchMigrationReceipt,UpgradeError>{
    if cells.len()>max_upgrade_batch(){return Err(UpgradeError::MigrationRejected);}
    if cells.is_empty(){
        return Ok(BatchMigrationReceipt{
            previous:Vec::new(),target_version:target.version,
            target_release_id:target.release_id,
        });
    }
    if schema.version!=target.state_schema{return Err(UpgradeError::WrongVersion);}
    let mut seen=HashSet::with_capacity(cells.len());
    let mut snapshots=Vec::with_capacity(cells.len());
    let mut prepared=Vec::with_capacity(cells.len());
    let mut prepared_bytes=0usize;
    // Phase 1: no Actor state locks are held during adaptation or
    // allocations. A source Actor may still handle messages here.
    for cell in cells{
        let id=(*cell as *const VersionedCell) as usize;
        if !seen.insert(id){return Err(UpgradeError::StateConflict);}
        let snapshot=cell.checkpoint();
        if snapshot.schema.type_id!=schema.type_id ||
           snapshot.code.version==target.version{
            return Err(UpgradeError::WrongVersion);
        }
        if snapshot.revision==u64::MAX{
            return Err(UpgradeError::RevisionExhausted);
        }
        let next=snapshot.schema.adapt(&schema,&snapshot.state)?;
        schema.validate(&next)?;
        // Check byte budget before taking a collection of Actor locks.
        let encoded_len=cel_schema::encoded_size(&next)?;
        prepared_bytes=prepared_bytes.checked_add(encoded_len)
            .ok_or(UpgradeError::MigrationRejected)?;
        if prepared_bytes>max_prepared_bytes {
            return Err(UpgradeError::MigrationRejected);
        }
        snapshots.push(snapshot);
        prepared.push(Some((schema.clone(),next)));
    }
    // Phase 2: acquire locks by stable process-local address so
    // concurrent batches never invert their Actor lock ordering.
    let mut order:Vec<usize>=(0..cells.len()).collect();
    order.sort_unstable_by_key(|&i|cells[i] as *const VersionedCell as usize);
    let mut guards=Vec::with_capacity(cells.len());
    for index in order{
        guards.push((index,lock(&cells[index].inner)));
    }
    // Validate the entire candidate set before modifying ANY Actor.
    for (index,inner) in &guards{
        let snapshot=&snapshots[*index];
        if inner.revision!=snapshot.revision ||
           inner.code.version!=snapshot.code.version ||
           inner.code.release_id!=snapshot.code.release_id ||
           inner.schema!=snapshot.schema{
            return Err(UpgradeError::StateConflict);
        }
        if inner.revision==u64::MAX{
            return Err(UpgradeError::RevisionExhausted);
        }
    }
    // Phase 3: all validation passed and all Actor locks are owned.
    // Every new schema/state was allocated in phase 1.
    let mut retired=Vec::with_capacity(cells.len());
    for (index,inner) in &mut guards{
        let (next_schema,next_state)=prepared[*index].take()
            .expect("prepared migration indexed once");
        let old_state=std::mem::replace(&mut inner.state,next_state);
        let old_code=std::mem::replace(&mut inner.code,Arc::clone(&target));
        inner.schema=next_schema;
        inner.revision+=1;
        retired.push((old_code,old_state));
    }
    drop(guards);
    dispose_guest(retired); // Native release destructor/FFI cleanup outside ALL locks.
    Ok(BatchMigrationReceipt{
        previous:snapshots,target_version:target.version,
        target_release_id:target.release_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use cel_schema::{Field, Kind};
    fn schema(version: u32) -> Schema {
        let mut fields = vec![Field { id: 1, name: "gold".into(), kind: Kind::I64, default: None }];
        if version == 2 {
            fields.push(Field { id: 2, name: "energy".into(), kind: Kind::U64, default: Some(Value::U64(100)) });
        }
        Schema { type_id: 15, version, fields }
    }
    #[test]
    fn migration_receipt_exact_rollback_restores_all_cells(){
        let first=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))
        ).unwrap();
        let second=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(8))]))
        ).unwrap();
        let receipt=migrate_additive_batch_checkpointed_bounded(
            &[&first,&second],Arc::new(CodeImage::new(2,[2;32],2,())),
            schema(2),1024
        ).unwrap();
        assert_eq!(receipt.len(),2);
        assert_eq!(receipt.target_version(),2);
        assert_eq!(receipt.target_release_id(),[2;32]);
        assert_eq!(first.version(),2);
        assert_eq!(second.version(),2);
        assert_eq!(receipt.rollback(&[&first,&second]),Ok(2));
        assert_eq!((first.version(),second.version()),(1,1));
        assert_eq!((first.revision(),second.revision()),(2,2));
        assert_eq!(receipt.rollback(&[&first,&second]),
            Err(UpgradeError::StateConflict));
    }
    #[test]
    fn paused_batch_migration_requires_every_actor_to_be_fully_drained(){
        use cel_runtime::{ActorDecision,Runtime};
        let mut runtime=Runtime::new(1,1).unwrap();
        let actor=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let state=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))
        ).unwrap();
        let pause=actor.request_pause_after_drain().unwrap();
        assert!(pause.is_quiescent());
        let receipt=migrate_additive_paused_batch(
            &[(&pause,&state)],
            Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)
        ).unwrap();
        assert_eq!(receipt.verify_published(&[&state]),Ok(()));
        assert_eq!(state.version(),2);
        assert_eq!(receipt.rollback(&[&state]),Ok(1));
        assert_eq!(state.version(),1);
        assert!(pause.resume());
        assert!(actor.try_send(5).is_ok());
        runtime.shutdown();
    }
    #[test]
    fn paused_batch_rejects_unfinished_actor_without_mutating_other_states(){
        use cel_runtime::{ActorDecision,Runtime};
        use std::sync::mpsc;
        use std::time::Duration;
        let mut runtime=Runtime::new(2,1).unwrap();
        let ready=runtime.spawn(2,|_:u64,_|ActorDecision::Continue).unwrap();
        let (entered_tx,entered_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let blocked=runtime.spawn(2,move |_:u64,_|{
            entered_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            ActorDecision::Continue
        }).unwrap();
        blocked.try_send(1).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let first=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(2))]))
        ).unwrap();
        let second=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(7))]))
        ).unwrap();
        let ready_pause=ready.request_pause_after_drain().unwrap();
        let pending_pause=blocked.request_pause_after_drain().unwrap();
        assert!(ready_pause.is_quiescent());
        assert!(!pending_pause.is_quiescent());
        assert!(matches!(
            migrate_additive_paused_batch(
                &[(&ready_pause,&first),(&pending_pause,&second)],
                Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)
            ),Err(UpgradeError::StateConflict)
        ));
        assert_eq!((first.version(),second.version()),(1,1));
        resume_tx.send(()).unwrap();
        let deadline=std::time::Instant::now()+Duration::from_secs(3);
        while !pending_pause.is_quiescent(){
            assert!(std::time::Instant::now()<deadline);
            std::thread::yield_now();
        }
        assert!(ready_pause.resume());
        assert!(pending_pause.resume());
        runtime.shutdown();
    }
    #[test]
    fn receipt_verify_published_accepts_exact_target_until_actor_turn(){
        let one=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))
        ).unwrap();
        let two=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(8))]))
        ).unwrap();
        let receipt=migrate_additive_batch_checkpointed(
            &[&one,&two],Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)
        ).unwrap();
        assert_eq!(receipt.verify_published(&[&one,&two]),Ok(()));
        assert_eq!(receipt.verify_published(&[&two,&one]),
            Err(UpgradeError::StateConflict));
        one.dispatch(|state|{
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(4));
            Ok(())
        }).unwrap();
        assert_eq!(receipt.verify_published(&[&one,&two]),
            Err(UpgradeError::StateConflict));
        assert_eq!(two.version(),2);
    }
    #[test]
    fn migration_receipt_rejects_replaced_release_even_with_same_version(){
        let cell=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))
        ).unwrap();
        let receipt=migrate_additive_batch_checkpointed(
            &[&cell],Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)
        ).unwrap();
        let retired={
            let mut inner=lock(&cell.inner);
            std::mem::replace(
                &mut inner.code,
                Arc::new(CodeImage::new(2,[9;32],2,()))
            )
        };
        drop(retired);
        assert_eq!(receipt.rollback(&[&cell]),Err(UpgradeError::StateConflict));
        assert_eq!(cell.version(),2);
        assert_eq!(lock(&cell.inner).code.release_id,[9;32]);
    }
    #[test]
    fn migration_receipt_budget_failure_does_not_change_any_actor(){
        let cell=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))
        ).unwrap();
        assert!(matches!(
            migrate_additive_batch_checkpointed_bounded(
                &[&cell],Arc::new(CodeImage::new(2,[2;32],2,())),
                schema(2),0
            ),Err(UpgradeError::MigrationRejected)
        ));
        assert_eq!(cell.version(),1);
        assert_eq!(cell.revision(),0);
    }
    #[test]
    fn migration_receipt_rejects_reordered_cells_and_intervening_turns(){
        let first=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))
        ).unwrap();
        let second=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(8))]))
        ).unwrap();
        let receipt=migrate_additive_batch_checkpointed_bounded(
            &[&first,&second],Arc::new(CodeImage::new(2,[2;32],2,())),
            schema(2),1024
        ).unwrap();
        assert_eq!(receipt.rollback(&[&second,&first]),
            Err(UpgradeError::StateConflict));
        first.dispatch(|value|{
            let Value::Record(fields)=value else{panic!("record")};
            fields.insert(1,Value::I64(4));
            Ok(())
        }).unwrap();
        assert_eq!(receipt.rollback(&[&first,&second]),
            Err(UpgradeError::StateConflict));
        assert_eq!(second.version(),2,
            "a conflict in any Actor must block rollback of ALL Actors");
    }
    #[test]
    fn preflight_snapshot_rejects_aba_from_external_publishers(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),3).unwrap());
        let upgrade=UpgradeCoordinator::new(Arc::clone(&registry));
        upgrade.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        upgrade.preflight(2).unwrap();
        registry.stage(CodeImage::new(3,[3;32],3,())).unwrap();
        drop(registry.activate(3).unwrap());
        drop(registry.activate(1).unwrap()); // ABA: back to the same version
        assert_eq!(upgrade.activate().err(),
            Some(UpgradeError::ConcurrentActivation));
        assert_eq!(registry.active().version,1);
        upgrade.cancel_prepared().unwrap();
        assert_eq!(registry.versions(),vec![1,3]);
    }
    #[test]
    fn superseded_release_unload_callback_runs_outside_coordinator_locks(){
        struct Reenter(Arc<Mutex<Option<std::sync::Weak<UpgradeCoordinator>>>>);
        impl Drop for Reenter{
            fn drop(&mut self){
                let coordinator=lock(&self.0).clone()
                    .expect("test coordinator captured");
                if let Some(coordinator)=coordinator.upgrade(){
                    assert_eq!(coordinator.phase(),ReleasePhase::Aborted);
                }
            }
        }
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),3).unwrap());
        let coordinator=Arc::new(UpgradeCoordinator::new(Arc::clone(&registry)));
        let callback=Arc::new(Mutex::new(None));
        *lock(&callback)=Some(Arc::downgrade(&coordinator));
        coordinator.prepare_verified(
            CodeImage::new(2,[2;32],2,Reenter(callback))
        ).unwrap();
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        coordinator.start_migration().unwrap();
        registry.stage(CodeImage::new(3,[3;32],3,())).unwrap();
        drop(registry.activate(3).unwrap());
        coordinator.abandon_superseded().unwrap();
        assert_eq!(registry.versions(),vec![1,3]);
    }
    #[test]
    fn superseded_publisher_can_release_pins_without_overwriting_successor(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),3).unwrap());
        let coordinator=UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        coordinator.start_migration().unwrap();
        assert_eq!(coordinator.abandon_superseded(),
            Err(UpgradeError::StateConflict));
        registry.stage(CodeImage::new(3,[3;32],3,())).unwrap();
        drop(registry.activate(3).unwrap());
        assert_eq!(coordinator.commit(false),
            Err(UpgradeError::ConcurrentActivation));
        assert_eq!(coordinator.abandon_superseded(),Ok(()));
        assert_eq!(coordinator.phase(),ReleasePhase::Aborted);
        assert_eq!(registry.active().version,3);
        assert_eq!(registry.versions(),vec![1,3]);
        assert_eq!(coordinator.abandon_superseded(),
            Err(UpgradeError::InvalidPhase));
    }
    #[test]
    fn success_gate_refuses_to_commit_a_superseded_release(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),3).unwrap());
        let coordinator=UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        coordinator.start_migration().unwrap();
        registry.stage(CodeImage::new(3,[3;32],3,())).unwrap();
        drop(registry.activate(3).unwrap());
        assert_eq!(coordinator.commit(true),
            Err(UpgradeError::ConcurrentActivation));
        assert_eq!(registry.active().version,3);
        assert_eq!(coordinator.phase(),ReleasePhase::Migrating);
    }
    #[test]
    fn rollback_detects_aba_after_target_was_published(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),3).unwrap());
        let upgrade=UpgradeCoordinator::new(Arc::clone(&registry));
        upgrade.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        upgrade.preflight(2).unwrap();
        drop(upgrade.activate().unwrap());
        upgrade.start_migration().unwrap();
        registry.stage(CodeImage::new(3,[3;32],3,())).unwrap();
        drop(registry.activate(3).unwrap());
        drop(registry.activate(2).unwrap()); // ABA: target looks active again
        assert_eq!(upgrade.commit(false),
            Err(UpgradeError::ConcurrentActivation));
        assert_eq!(registry.active().version,2);
        assert_eq!(upgrade.phase(),ReleasePhase::Migrating);
    }
    #[test]
    fn preflight_cas_refuses_to_overwrite_a_concurrent_default_release(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),3).unwrap());
        let upgrade=UpgradeCoordinator::new(Arc::clone(&registry));
        upgrade.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        upgrade.preflight(2).unwrap();
        registry.stage(CodeImage::new(3,[3;32],3,())).unwrap();
        drop(registry.activate(3).unwrap());
        assert!(matches!(upgrade.activate(),
            Err(UpgradeError::ConcurrentActivation)));
        assert_eq!(registry.active().version,3);
        assert_eq!(upgrade.phase(),ReleasePhase::Preflight);
        upgrade.cancel_prepared().unwrap();
        assert_eq!(upgrade.phase(),ReleasePhase::Aborted);
        assert_eq!(registry.active().version,3);
        assert_eq!(registry.versions(),vec![1,3]);
    }
    struct NativeDropFailure(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for NativeDropFailure{
        fn drop(&mut self){
            self.0.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
            panic!("native library close hook failed");
        }
    }
    #[test]
    fn cancel_prepared_does_not_unwind_on_native_image_unload_failure(){
        use std::sync::atomic::{AtomicUsize,Ordering};
        let drops=Arc::new(AtomicUsize::new(0));
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),2
        ).unwrap());
        let coordinator=UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(
            2,[2;32],2,NativeDropFailure(Arc::clone(&drops))
        )).unwrap();
        coordinator.preflight(2).unwrap();
        assert_eq!(coordinator.cancel_prepared(),Ok(()));
        assert_eq!(coordinator.phase(),ReleasePhase::Aborted);
        assert_eq!(registry.versions(),vec![1]);
        assert_eq!(drops.load(Ordering::SeqCst),1);
    }
    #[test]
    fn aborting_a_published_native_image_survives_unload_panic(){
        use std::sync::atomic::{AtomicUsize,Ordering};
        let drops=Arc::new(AtomicUsize::new(0));
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),2
        ).unwrap());
        let coordinator=UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(
            2,[2;32],2,NativeDropFailure(Arc::clone(&drops))
        )).unwrap();
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        coordinator.start_migration().unwrap();
        assert_eq!(coordinator.commit(false),Ok(()));
        assert_eq!(registry.active_ticket().0,1);
        assert_eq!(coordinator.phase(),ReleasePhase::Aborted);
        assert_eq!(drops.load(Ordering::SeqCst),1);
    }
    #[test]
    fn prepared_release_can_be_cancelled_without_running_migration(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),2).unwrap());
        let upgrade=UpgradeCoordinator::new(Arc::clone(&registry));
        upgrade.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        upgrade.cancel_prepared().unwrap();
        assert_eq!(upgrade.phase(),ReleasePhase::Aborted);
        assert_eq!(registry.versions(),vec![1]);
        assert_eq!(upgrade.cancel_prepared(),Err(UpgradeError::InvalidPhase));
    }
    #[test]
    fn prepared_image_survives_concurrent_registry_reclaim_until_commit(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),2).unwrap());
        let coordinator=UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        assert!(!registry.retire_if_unpinned(2));
        coordinator.preflight(2).unwrap();
        assert!(!registry.retire_if_unpinned(2));
        drop(coordinator.activate().unwrap());
        coordinator.start_migration().unwrap();
        coordinator.commit(false).unwrap();
        assert_eq!(registry.active().version,1);
        assert_eq!(registry.versions(),vec![1]);
    }
    #[test]
    fn failed_stage_destructor_may_reenter_upgrade_phase_without_deadlocking(){
        struct Reenter(Arc<Mutex<Option<std::sync::Weak<UpgradeCoordinator>>>>);
        impl Drop for Reenter{
            fn drop(&mut self){
                let weak=lock(&self.0).clone().expect("coordinator published");
                if let Some(coordinator)=weak.upgrade(){
                    assert_eq!(coordinator.phase(),ReleasePhase::Discovered);
                }
            }
        }
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),1).unwrap());
        let coordinator=Arc::new(UpgradeCoordinator::new(registry));
        let link=Arc::new(Mutex::new(
            None::<std::sync::Weak<UpgradeCoordinator>>));
        *lock(&link)=Some(Arc::downgrade(&coordinator));
        let rejected=CodeImage::new(2,[2;32],2,Reenter(link));
        assert_eq!(coordinator.prepare_verified(rejected),
            Err(UpgradeError::RetentionLimit));
        assert_eq!(coordinator.phase(),ReleasePhase::Discovered);
    }
    #[test]
    fn preflight_rejects_downgrade_and_reused_release_identity(){
        let registry=Arc::new(CodeRegistry::new(
            CodeImage::new(10,[10;32],1,()),4).unwrap());
        let downgrade=UpgradeCoordinator::new(Arc::clone(&registry));
        downgrade.prepare_verified(CodeImage::new(9,[9;32],1,())).unwrap();
        assert_eq!(downgrade.preflight(9),Err(UpgradeError::WrongVersion));
        assert_eq!(downgrade.phase(),ReleasePhase::Prepared);
        assert_eq!(registry.active().version,10);
        let same_identity=UpgradeCoordinator::new(Arc::clone(&registry));
        same_identity.prepare_verified(CodeImage::new(11,[10;32],1,())).unwrap();
        assert_eq!(same_identity.preflight(11),Err(UpgradeError::WrongVersion));
        assert_eq!(registry.active().version,10);
        // A distinct forward release remains eligible for activation
        // without modifying the active version during preflight.
        let forward=UpgradeCoordinator::new(Arc::clone(&registry));
        forward.prepare_verified(CodeImage::new(12,[12;32],1,())).unwrap();
        assert_eq!(forward.preflight(12),Ok(()));
        assert_eq!(registry.active().version,10);
    }

    #[test]
    fn failed_health_check_restores_previous_default_and_keeps_version_pinned() {
        let registry = Arc::new(CodeRegistry::new(
            CodeImage::new(1, [1; 32], 1, ()), 2).unwrap());
        let coordinator = UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(2, [2; 32], 2, ())).unwrap();
        assert_eq!(coordinator.preflight(1), Err(UpgradeError::WrongVersion));
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        // The registry cannot reclaim the former default during migration.
        assert!(registry.reclaim().is_empty());
        coordinator.start_migration().unwrap();
        coordinator.commit(false).unwrap();
        assert_eq!(coordinator.phase(), ReleasePhase::Aborted);
        assert_eq!(registry.active().version, 1);
        assert_eq!(registry.versions(), vec![1]);
        assert!(registry.reclaim().is_empty());
    }
    #[test]
    fn rejected_release_remains_available_while_old_continuation_pins_it() {
        let registry = Arc::new(CodeRegistry::new(
            CodeImage::new(1,[1;32],1,()),2).unwrap());
        let coordinator = UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(2,[2;32],2,())).unwrap();
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        // A suspended native callback retains version 2 even after
        // a default release rollback.
        let pending=registry.pin(2).unwrap();
        coordinator.start_migration().unwrap();
        coordinator.commit(false).unwrap();
        assert_eq!(registry.active().version,1);
        assert_eq!(registry.versions(),vec![1,2]);
        assert!(!registry.retire_if_unpinned(2));
        drop(pending);
        assert!(registry.retire_if_unpinned(2));
        assert_eq!(registry.versions(),vec![1]);
    }
    #[test]
    fn failed_rollback_never_overwrites_concurrent_activation() {
        let registry = Arc::new(CodeRegistry::new(
            CodeImage::new(1, [1; 32], 1, ()), 3).unwrap());
        let coordinator = UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(2, [2; 32], 2, ())).unwrap();
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        coordinator.start_migration().unwrap();
        registry.stage(CodeImage::new(3, [3; 32], 3, ())).unwrap();
        drop(registry.activate(3).unwrap()); // Outside publisher.
        assert_eq!(coordinator.commit(false), Err(UpgradeError::ConcurrentActivation));
        assert_eq!(registry.active().version, 3);
        assert_eq!(coordinator.phase(), ReleasePhase::Migrating);
    }
    #[test]
    fn successful_health_check_keeps_new_default_and_releases_old_pin() {
        let registry = Arc::new(CodeRegistry::new(
            CodeImage::new(1, [1; 32], 1, ()), 2).unwrap());
        let coordinator = UpgradeCoordinator::new(Arc::clone(&registry));
        coordinator.prepare_verified(CodeImage::new(2, [2; 32], 2, ())).unwrap();
        coordinator.preflight(2).unwrap();
        drop(coordinator.activate().unwrap());
        coordinator.start_migration().unwrap();
        coordinator.commit(true).unwrap();
        assert_eq!(registry.active().version, 2);
        assert_eq!(registry.reclaim(), vec![1]);
    }
    #[test]
    fn same_version_different_image_cannot_bypass_migration_validation() {
        let v1 = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
        let cell = VersionedCell::new(v1, schema(1),
            Value::Record(BTreeMap::from([(1, Value::I64(10))]))).unwrap();
        let replacement = Arc::new(CodeImage::new(1, [9; 32], 1, ()));
        assert_eq!(cell.migrate_additive(Arc::clone(&replacement), schema(1)),
            Err(UpgradeError::WrongVersion));
        assert_eq!(cell.migrate(replacement, schema(1), |_| Ok(Value::Null)),
            Err(UpgradeError::WrongVersion));
        assert_eq!(cell.version(), 1);
    }
    #[test]
    fn old_native_image_destructor_may_reenter_cell_after_additive_migration() {
        struct Reenter(Arc<Mutex<Option<std::sync::Weak<VersionedCell>>>>);
        impl Drop for Reenter {
            fn drop(&mut self) {
                let weak = lock(&self.0).clone().expect("test cell published");
                let cell = weak.upgrade().expect("cell alive during replacement");
                assert_eq!(cell.version(), 2);
            }
        }
        let link = Arc::new(Mutex::new(None));
        let cell = Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1, [1; 32], 1, Reenter(Arc::clone(&link)))),
            schema(1),
            Value::Record(BTreeMap::from([(1, Value::I64(10))])),
        ).unwrap());
        *lock(&link) = Some(Arc::downgrade(&cell));
        cell.migrate_additive(
            Arc::new(CodeImage::new(2, [2; 32], 2, ())),
            schema(2),
        ).unwrap();
        assert_eq!(cell.version(), 2);
    }
    #[test]
    fn old_native_image_destructor_may_reenter_after_converter_migration() {
        struct Reenter(Arc<Mutex<Option<std::sync::Weak<VersionedCell>>>>);
        impl Drop for Reenter {
            fn drop(&mut self) {
                let weak = lock(&self.0).clone().expect("test cell published");
                let cell = weak.upgrade().expect("cell alive during replacement");
                assert_eq!(cell.version(), 2);
            }
        }
        let link = Arc::new(Mutex::new(None));
        let cell = Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1, [1; 32], 1, Reenter(Arc::clone(&link)))),
            schema(1),
            Value::Record(BTreeMap::from([(1, Value::I64(10))])),
        ).unwrap());
        *lock(&link) = Some(Arc::downgrade(&cell));
        cell.migrate(
            Arc::new(CodeImage::new(2, [2; 32], 2, ())),
            schema(2),
            |_| Ok(Value::Record(BTreeMap::from([
                (1, Value::I64(10)), (2, Value::U64(100)),
            ]))),
        ).unwrap();
        assert_eq!(cell.version(), 2);
    }
    #[test]
    fn new_actor_state_materializes_missing_defaulted_schema_fields(){
        let s=schema(2);
        let cell=VersionedCell::new(Arc::new(CodeImage::new(2,[2;32],2,())),
            s,Value::Record(BTreeMap::from([(1,Value::I64(4))]))).unwrap();
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([
                (1,Value::I64(4)),(2,Value::U64(100))
            ])));
    }
    #[test]
    fn optimistic_dispatch_allows_reentrant_read_and_commits_once(){
        let cell=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(4))]))
        ).unwrap();
        let result=cell.dispatch_optimistic(|state|{
            assert_eq!(cell.version(),1);
            assert_eq!(cell.revision(),0);
            assert_eq!(cell.checkpoint().version(),1);
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(7));
            Ok(17)
        });
        assert_eq!(result,Ok(17));
        assert_eq!(cell.revision(),1);
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(7))])));
    }
    #[test]
    fn optimistic_dispatch_conflict_drops_callback_result_after_state_unlock(){
        struct Reenter(Arc<VersionedCell>);
        impl Drop for Reenter{
            fn drop(&mut self){
                assert_eq!(self.0.version(),1);
                assert_eq!(self.0.revision(),1);
            }
        }
        let cell=Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))]))
        ).unwrap());
        let owned=Arc::clone(&cell);
        let result=cell.dispatch_optimistic(move|state|{
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(99));
            // Reenter the same cell as a normal handler while the
            // optimistic shadow still holds its stale snapshot.
            owned.dispatch(|current|{
                let Value::Record(fields)=current else{panic!("record")};
                fields.insert(1,Value::I64(12));
                Ok(())
            }).unwrap();
            Ok(Reenter(Arc::clone(&owned)))
        });
        assert!(matches!(result,Err(UpgradeError::StateConflict)));
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(12))])));
    }
    struct PanicTwice(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for PanicTwice{
        fn drop(&mut self){
            self.0.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
            panic!("guest native panic payload failed its own teardown");
        }
    }
    #[test]
    fn serialized_and_optimistic_handlers_survive_nested_panic_payload_drop(){
        use std::sync::atomic::{AtomicUsize,Ordering};
        let cell=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(4))]))
        ).unwrap();
        let dropped=Arc::new(AtomicUsize::new(0));
        let first=Arc::clone(&dropped);
        assert_eq!(cell.dispatch(move|state|->Result<(),UpgradeError>{
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(90));
            std::panic::panic_any(PanicTwice(first))
        }),Err(UpgradeError::HandlerPanicked));
        let second=Arc::clone(&dropped);
        assert_eq!(cell.dispatch_optimistic(move|state|->Result<(),UpgradeError>{
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(91));
            std::panic::panic_any(PanicTwice(second))
        }),Err(UpgradeError::HandlerPanicked));
        assert_eq!(cell.revision(),0);
        assert_eq!(cell.snapshot().unwrap().0,1);
        assert_eq!(dropped.load(Ordering::SeqCst),2);
    }
    #[test]
    fn migration_nested_panic_payload_does_not_publish_mixed_release(){
        use std::sync::atomic::{AtomicUsize,Ordering};
        let cell=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(4))]))
        ).unwrap();
        let dropped=Arc::new(AtomicUsize::new(0));
        let pin=Arc::clone(&dropped);
        let failure=cell.migrate(
            Arc::new(CodeImage::new(2,[2;32],2,())),schema(2),
            move|_|->Result<Value,UpgradeError>{
                std::panic::panic_any(PanicTwice(pin))
            }
        );
        assert_eq!(failure,Err(UpgradeError::MigrationPanicked));
        assert_eq!(cell.version(),1);
        assert_eq!(cell.revision(),0);
        assert_eq!(dropped.load(Ordering::SeqCst),1);
    }
    #[test]
    fn optimistic_dispatch_panic_payload_reenters_state_safely(){
        struct Reenter(Arc<VersionedCell>);
        impl Drop for Reenter{
            fn drop(&mut self){
                assert_eq!(self.0.version(),1);
                assert_eq!(self.0.revision(),0);
            }
        }
        let cell=Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))]))
        ).unwrap());
        let owned=Arc::clone(&cell);
        let failure=cell.dispatch_optimistic(move|state|->Result<(),UpgradeError>{
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(99));
            std::panic::panic_any(Reenter(owned));
        });
        assert_eq!(failure,Err(UpgradeError::HandlerPanicked));
        assert_eq!(cell.revision(),0);
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(10))])));
    }
    #[test]
    fn optimistic_dispatch_rejects_concurrent_update_without_overwriting_it(){
        use std::sync::mpsc;
        let cell=Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(4))]))
        ).unwrap());
        let (started_tx,started_rx)=mpsc::channel();
        let (resume_tx,resume_rx)=mpsc::channel();
        let capture=Arc::clone(&cell);
        let worker=std::thread::spawn(move||capture.dispatch_optimistic(|state|{
            started_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(40));
            Ok(())
        }));
        started_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        cell.dispatch(|state|{
            let Value::Record(fields)=state else{panic!("record")};
            fields.insert(1,Value::I64(5));
            Ok(())
        }).unwrap();
        resume_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap(),Err(UpgradeError::StateConflict));
        assert_eq!(cell.revision(),1);
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(5))])));
    }
    #[test]
    fn dispatch_panic_payload_destructor_may_query_actor_after_lock_release() {
        struct Reenter(Arc<VersionedCell>);
        impl Drop for Reenter {
            fn drop(&mut self) {
                assert_eq!(self.0.version(),1);
                assert_eq!(self.0.revision(),0);
            }
        }
        let cell=Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),
            schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))]))
        ).unwrap());
        let owner=Arc::clone(&cell);
        assert_eq!(cell.dispatch(move|state| -> Result<(),UpgradeError> {
            let Value::Record(fields)=state else {panic!("record")};
            fields.insert(1,Value::I64(999));
            std::panic::panic_any(Reenter(owner));
        }),Err(UpgradeError::HandlerPanicked));
        assert_eq!(cell.revision(),0);
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(10))])));
    }
    #[test]
    fn dispatch_rejected_result_destructor_can_query_actor() {
        struct Reenter(Arc<VersionedCell>);
        impl Drop for Reenter {
            fn drop(&mut self) {
                assert_eq!(self.0.revision(),0);
                assert_eq!(self.0.version(),1);
            }
        }
        let cell=Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),
            schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))]))
        ).unwrap());
        let owner=Arc::clone(&cell);
        let error=cell.dispatch(move|state| {
            let Value::Record(fields)=state else {panic!("record")};
            fields.insert(1,Value::Bool(true)); // deliberately invalid
            Ok(Reenter(owner))
        }).err().unwrap();
        assert_eq!(error,UpgradeError::Schema(SchemaError::WrongType(1)));
        assert_eq!(cell.revision(),0);
    }
    #[test]
    fn converter_can_reenter_read_only_actor_apis_without_deadlock() {
        let cell=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),
            schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))])),
        ).unwrap();
        let pin=Arc::new(CodeImage::new(2,[2;32],2,()));
        cell.migrate(pin,schema(2),|old|{
            assert_eq!(cell.version(),1);
            assert_eq!(cell.revision(),0);
            assert_eq!(cell.checkpoint().version(),1);
            let Value::Record(mut fields)=old.clone() else {panic!("record")};
            fields.insert(2,Value::U64(100));
            Ok(Value::Record(fields))
        }).unwrap();
        assert_eq!(cell.version(),2);
        assert_eq!(cell.revision(),1);
    }
    #[test]
    fn concurrent_dispatch_during_conversion_aborts_migration_without_losing_update(){
        use std::sync::mpsc;
        let cell=Arc::new(VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),
            schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))])),
        ).unwrap());
        let (started,go)=mpsc::channel();
        let (resume,continue_rx)=mpsc::channel();
        let worker=Arc::clone(&cell);
        let thread=std::thread::spawn(move||worker.migrate(
            Arc::new(CodeImage::new(2,[2;32],2,())),schema(2),|old|{
                started.send(()).unwrap();
                continue_rx.recv().unwrap();
                let Value::Record(mut fields)=old.clone() else {panic!("record")};
                fields.insert(2,Value::U64(100));
                Ok(Value::Record(fields))
            }));
        go.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        cell.dispatch(|value|{
            let Value::Record(fields)=value else {panic!("record")};
            fields.insert(1,Value::I64(11));
            Ok(())
        }).unwrap();
        resume.send(()).unwrap();
        assert_eq!(thread.join().unwrap(),Err(UpgradeError::StateConflict));
        assert_eq!(cell.version(),1);
        assert_eq!(cell.revision(),1);
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(11))])));
    }
    #[test]
    fn additive_batch_commits_two_actor_states_and_preserves_revisions() {
        let old=Arc::new(CodeImage::new(1,[1;32],1,()));
        let left=VersionedCell::new(Arc::clone(&old),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))]))).unwrap();
        let right=VersionedCell::new(old,schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(20))]))).unwrap();
        let upgraded=Arc::new(CodeImage::new(2,[2;32],2,()));
        assert_eq!(migrate_additive_batch(
            &[&right,&left],upgraded,schema(2)
        ),Ok(2));
        assert_eq!(left.version(),2);
        assert_eq!(right.version(),2);
        assert_eq!(left.revision(),1);
        assert_eq!(right.revision(),1);
        assert_eq!(decode(&left.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([
                (1,Value::I64(10)),(2,Value::U64(100))])));
        assert_eq!(decode(&right.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([
                (1,Value::I64(20)),(2,Value::U64(100))])));
    }
    #[test]
    fn additive_batch_rejects_foreign_type_without_touching_other_actor() {
        let old=Arc::new(CodeImage::new(1,[1;32],1,()));
        let left=VersionedCell::new(Arc::clone(&old),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))]))).unwrap();
        let mut foreign=schema(1);
        foreign.type_id=999;
        let right=VersionedCell::new(old,foreign,
            Value::Record(BTreeMap::from([(1,Value::I64(20))]))).unwrap();
        assert_eq!(migrate_additive_batch(&[&left,&right],
            Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)),
            Err(UpgradeError::WrongVersion));
        assert_eq!(left.version(),1);
        assert_eq!(left.revision(),0);
        assert_eq!(right.version(),1);
        assert_eq!(right.revision(),0);
    }
    #[test]
    fn batch_restore_recovers_all_original_states_after_additive_upgrade() {
        let v1=Arc::new(CodeImage::new(1,[1;32],1,()));
        let a=VersionedCell::new(Arc::clone(&v1),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))).unwrap();
        let b=VersionedCell::new(v1,schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(5))]))).unwrap();
        let before_a=a.checkpoint();
        let before_b=b.checkpoint();
        assert_eq!(migrate_additive_batch(&[&a,&b],
            Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)),Ok(2));
        assert_eq!(restore_batch_after_upgrade(
            &[(&b,&before_b),(&a,&before_a)],2),Ok(2));
        assert_eq!((a.version(),b.version()),(1,1));
        assert_eq!((a.revision(),b.revision()),(2,2));
        assert_eq!(decode(&a.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(3))])));
        assert_eq!(decode(&b.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1,Value::I64(5))])));
    }
    #[test]
    fn batch_restore_rejects_post_upgrade_message_without_partial_rollback(){
        let v1=Arc::new(CodeImage::new(1,[1;32],1,()));
        let a=VersionedCell::new(Arc::clone(&v1),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(3))]))).unwrap();
        let b=VersionedCell::new(v1,schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(5))]))).unwrap();
        let prior_a=a.checkpoint();
        let prior_b=b.checkpoint();
        migrate_additive_batch(&[&a,&b],
            Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)).unwrap();
        b.dispatch(|state|{
            let Value::Record(fields)=state else {panic!("record")};
            fields.insert(1,Value::I64(99));
            Ok(())
        }).unwrap();
        assert_eq!(restore_batch_after_upgrade(
            &[(&a,&prior_a),(&b,&prior_b)],2),
            Err(UpgradeError::StateConflict));
        assert_eq!((a.version(),b.version()),(2,2));
        assert_eq!((a.revision(),b.revision()),(1,2));
        assert_eq!(decode(&b.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([
                (1,Value::I64(99)),(2,Value::U64(100))])));
    }
    #[test]
    fn bounded_batch_rejects_large_candidate_set_without_partial_publish() {
        use cel_schema::{Field,Kind};
        let first_schema=Schema {
            type_id:18,version:1,
            fields:vec![Field{id:1,name:"bytes".into(),kind:Kind::Bytes,default:None}],
        };
        let next_schema=Schema {
            type_id:18,version:2,fields:first_schema.fields.clone(),
        };
        let old=Arc::new(CodeImage::new(1,[1;32],1,()));
        let make=||VersionedCell::new(
            Arc::clone(&old),first_schema.clone(),
            Value::Record(BTreeMap::from([(1,Value::Bytes(vec![42;128]))])),
        ).unwrap();
        let one=make();
        let two=make();
        let result=migrate_additive_batch_bounded(
            &[&one,&two],Arc::new(CodeImage::new(2,[2;32],2,())),
            next_schema,128,
        );
        assert_eq!(result,Err(UpgradeError::MigrationRejected));
        assert_eq!(one.version(),1);
        assert_eq!(two.version(),1);
        assert_eq!(one.revision(),0);
        assert_eq!(two.revision(),0);
    }
    #[test]
    fn additive_batch_rejects_duplicate_actors_before_mutation() {
        let cell=VersionedCell::new(
            Arc::new(CodeImage::new(1,[1;32],1,())),schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(10))])),
        ).unwrap();
        assert_eq!(migrate_additive_batch(&[&cell,&cell],
            Arc::new(CodeImage::new(2,[2;32],2,())),schema(2)),
            Err(UpgradeError::StateConflict));
        assert_eq!(cell.version(),1);
        assert_eq!(cell.revision(),0);
    }
    #[test]
    fn single_additive_migration_is_idempotent_only_for_identical_release(){
        let first=Arc::new(CodeImage::new(1,[1;32],1,()));
        let cell=VersionedCell::new(first,schema(1),
            Value::Record(BTreeMap::from([(1,Value::I64(9))]))).unwrap();
        let v2=Arc::new(CodeImage::new(2,[2;32],2,()));
        cell.migrate_additive(Arc::clone(&v2),schema(2)).unwrap();
        assert_eq!(cell.revision(),1);
        cell.migrate_additive(v2,schema(2)).unwrap();
        assert_eq!(cell.revision(),1);
        assert_eq!(cell.migrate_additive(
            Arc::new(CodeImage::new(2,[8;32],2,())),schema(2)
        ),Err(UpgradeError::WrongVersion));
        assert_eq!(cell.version(),2);
        assert_eq!(cell.revision(),1);
    }
    #[test]
    fn checkpoint_restores_only_one_unmodified_upgrade_turn() {
        let cell = VersionedCell::new(
            Arc::new(CodeImage::new(1, [1; 32], 1, ())),
            schema(1),
            Value::Record(BTreeMap::from([(1, Value::I64(10))])),
        ).unwrap();
        let checkpoint = cell.checkpoint();
        assert_eq!(checkpoint.revision(), 0);
        assert_eq!(checkpoint.version(), 1);
        cell.migrate_additive(
            Arc::new(CodeImage::new(2, [2; 32], 2, ())),
            schema(2),
        ).unwrap();
        assert_eq!(cell.revision(), 1);
        cell.restore_after_upgrade(checkpoint.clone(), 2).unwrap();
        assert_eq!(cell.version(), 1);
        assert_eq!(cell.revision(), 2);
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1, Value::I64(10))])));
        assert_eq!(cell.restore_after_upgrade(checkpoint, 2),
            Err(UpgradeError::StateConflict));
    }
    #[test]
    fn checkpoint_rejects_new_messages_and_foreign_actor_state() {
        let original = Value::Record(BTreeMap::from([(1, Value::I64(10))]));
        let cell = VersionedCell::new(
            Arc::new(CodeImage::new(1, [1; 32], 1, ())),
            schema(1), original.clone(),
        ).unwrap();
        let other = VersionedCell::new(
            Arc::new(CodeImage::new(1, [1; 32], 1, ())),
            schema(1), original,
        ).unwrap();
        let old = cell.checkpoint();
        let foreign = other.checkpoint();
        cell.migrate_additive(
            Arc::new(CodeImage::new(2, [2; 32], 2, ())),
            schema(2),
        ).unwrap();
        assert_eq!(cell.restore_after_upgrade(foreign, 2),
            Err(UpgradeError::StateConflict));
        cell.dispatch(|state| {
            let Value::Record(record) = state else { panic!("record expected") };
            record.insert(1, Value::I64(20));
            Ok(())
        }).unwrap();
        assert_eq!(cell.revision(), 2);
        assert_eq!(cell.restore_after_upgrade(old, 2),
            Err(UpgradeError::StateConflict));
        assert_eq!(cell.version(), 2);
        assert!(matches!(
            decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(record) if record.get(&1) == Some(&Value::I64(20))
        ));
    }
    #[test]
    fn revision_exhaustion_fails_closed_without_running_handler() {
        let cell = VersionedCell::new(
            Arc::new(CodeImage::new(1, [1; 32], 1, ())),
            schema(1),
            Value::Record(BTreeMap::from([(1, Value::I64(10))])),
        ).unwrap();
        lock(&cell.inner).revision = u64::MAX;
        let invoked = std::cell::Cell::new(false);
        assert_eq!(cell.dispatch(|_| {
            invoked.set(true);
            Ok(())
        }), Err(UpgradeError::RevisionExhausted));
        assert!(!invoked.get());
    }
    #[test]
    fn migration_preserves_gold_and_fails_atomically() {
        let v1 = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
        let v2 = Arc::new(CodeImage::new(2, [2; 32], 2, ()));
        let cell = VersionedCell::new(v1, schema(1),
            Value::Record(BTreeMap::from([(1, Value::I64(10))]))).unwrap();
        assert_eq!(cell.migrate(Arc::clone(&v2), schema(2), |_| Err(UpgradeError::MigrationRejected)),
            Err(UpgradeError::MigrationRejected));
        assert_eq!(cell.version(), 1);
        cell.migrate_additive(v2, schema(2)).unwrap();
        assert_eq!(cell.version(), 2);
        assert_eq!(decode(&cell.snapshot().unwrap().1).unwrap(),
            Value::Record(BTreeMap::from([(1, Value::I64(10)), (2, Value::U64(100))])));
    }
}
