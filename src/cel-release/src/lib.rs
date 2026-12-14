//! Provisional signed-native-release lifecycle coordinator.
//! No unverified bundle can enter the normal prepare path.
//! This manages an active DEFAULT program; existing Actors remain bound to
//! their previous snapshot until migrate_actor() succeeds at a dispatch boundary.
//! It deliberately does NOT promise transactional rollback of I/O side effects.
// Release prepare/activate entry points take the full signed-bundle context
// (catalog, schema, contract, pins, deadlines) in ABI order. Bundling those
// into a struct would hide which field is actually verified; the
// argument-count lint is allowed for this crate only.
#![allow(clippy::too_many_arguments)]
use std::collections::{BTreeMap,HashMap};
use std::path::Path;
use std::sync::{Arc,Mutex,MutexGuard};
use std::time::{Duration,Instant};
use ed25519_dalek::VerifyingKey;
use cel_app::{GuestActorBatch,GuestBatchError,GuestError,GuestProgram,StateTicket,VersionedActorRef};
use cel_arb::{verify,VerifiedBundle};
use cel_cache::ImageCache;
use cel_code_lifetime::CodeImage;
use cel_counter::CounterJournal;
use cel_lifecycle::{
 ImagePin,ResidencyRegistry,RetainReason,RetentionReport,CallbackId,CallbackRegistry
};
use cel_schema::{Schema,Value,AsyncActorSnapshotContract,AsyncActorDirectory,AsyncStatePatchPlan,AsyncStatePatchDirectory,decode};
use cel_runtime::Runtime;
use cel_inbox::{ActorKey,DurableInbox};
use cel_abi::ActorHandle;
use celc_continuation::ContinuationPlan;
use cel_async_vm::AwaitRequest;
use cel_async_host::{AsyncSession,ReplyPort};
use cel_effects_executor::EffectHandle;
use cel_wire::{MessageCatalog,WireRegistry};
use cel_nested_vm::{eval,guest_actor_migration::GuestActorSource};

pub mod stackless;
pub use stackless::{prepare_signed_stackless,PreparedStacklessRelease,StacklessReleaseError,StacklessSpawnError};
pub mod actor_async_commit;
pub use actor_async_commit::{AsyncCommitSession,AsyncCommitError,CommitProgress};
pub mod actor_router;
pub use actor_router::{RoutedActorMessage,PendingAsyncRoute,RouteReject,
 RoutedActorRef,RoutedWireMessage,WireRouteReject,WirePacketReject};
pub mod actor_route_pump;
pub use actor_route_pump::{ActorRoutePump,RouteCompletion,RouteCompletionError,EncodedRouteCompletion};
pub mod durable_wire_gate;
pub use durable_wire_gate::{DurableWireGate,WireGateAdmission,WireGateError,
 PreparedWireIntent,DispatchedWireIntent,ExistingWireRequest,
 ReconciliationContext,ReconcileError};
pub mod durable_route_pump;
pub use durable_route_pump::{
 DurableActorRoutePump,DurableIngress,DurableIngressError,
 DurableIngressReject,DurablePacketReject,DurableResult
};
pub mod durable_tcp_bridge;
pub mod durable_tcp_service;
pub use durable_tcp_service::{DurableTcpService,DurableTcpEvent,DurableTcpStats};
pub use durable_tcp_bridge::{DurableTcpBridge,TcpAdmission,TcpCompletion,
 TcpIngressReject,TcpWrite};
pub mod async_admission;
pub use async_admission::{AsyncAdmission,AsyncPermit,AdmissionError,AdmissionStats};
pub mod effect_admission;
pub use effect_admission::{EffectAdmission,EffectPermit,EffectLimitError,EffectStats};

/// Accept exclusively metadata from a cryptographically VerifiedBundle.
/// Caller MUST verify signature, rollback floor and target before this
/// function. Never read an unverified filesystem sidecar for routing.
fn verified_async_contract(
 verified:&VerifiedBundle,schema:&Schema
)->Result<Option<Vec<u8>>,Error>{
 match verified.bundle().entries.get("metadata/actor-async-contract.bin"){
  Some(entry)=>{
   if entry.kind!=2{return Err(Error::InvalidSchema);}
   // Both the v1 single-handler manifest and the newer bounded
   // multi-handler directory are admitted ONLY after ARB signature
   // verification. Never guess an unknown format as a valid handler.
   if let Ok(directory)=AsyncActorDirectory::decode(&entry.bytes){
    directory.validate(schema).map_err(|e|Error::Async(format!(
     "signed Actor async directory/schema mismatch: {e:?}"
    )))?;
   }else{
    let contract=AsyncActorSnapshotContract::decode(&entry.bytes)
     .map_err(|e|Error::Async(format!("signed Actor async contract: {e:?}")))?;
    contract.validate(schema)
     .map_err(|e|Error::Async(format!(
      "Actor async contract/schema mismatch: {e:?}"
     )))?;
   }
   Ok(Some(entry.bytes.clone()))
  }
  None=>Ok(None),
 }
}
/// A post-await Actor mutation plan is executable authorization
/// metadata: NEVER accept it from a loose sidecar or the client wire.
/// It must be included in the SAME Ed25519-verified release as its
/// native async Handler and signed snapshot contract.
fn verified_async_state_patch(
 verified:&VerifiedBundle,schema:&Schema,
 async_contract:Option<&[u8]>
)->Result<Option<Vec<u8>>,Error>{
 let single=verified.bundle().entries.get(
  "metadata/actor-async-patch.bin"
 );
 let multiple=verified.bundle().entries.get(
  "metadata/actor-async-patches.bin"
 );
 if single.is_some()&&multiple.is_some(){
  return Err(Error::InvalidSchema);
 }
 let Some(entry)=single.or(multiple) else{return Ok(None);};
 if entry.kind!=2{return Err(Error::InvalidSchema);}
 let bytes=async_contract.ok_or_else(||Error::Async(
  "signed state patch requires signed Actor async contract".into()
 ))?;
 if multiple.is_some(){
  // A multi-handler patch directory MUST be bound to a signed
  // multi-handler async contract, never a single handler manifest.
  let directory=AsyncActorDirectory::decode(bytes).map_err(|e|
   Error::Async(format!("signed multi-async directory required: {e:?}"))
  )?;
  directory.validate(schema).map_err(|e|
   Error::Async(format!("signed multi-async contract mismatch: {e:?}"))
  )?;
  let patches=AsyncStatePatchDirectory::decode(&entry.bytes,schema)
   .map_err(|e|Error::Async(format!(
    "signed multi-async patch directory invalid: {e:?}"
   )))?;
  for patch in &patches.patches{
   if !directory.handlers.iter().any(|handler|
    handler.message_id==patch.message_id
   ){return Err(Error::InvalidSchema);}
  }
 }else{
  let patch=AsyncStatePatchPlan::decode(&entry.bytes,schema)
   .map_err(|e|Error::Async(format!(
    "invalid signed post-await state patch: {e:?}"
   )))?;
  let permitted=if let Ok(directory)=AsyncActorDirectory::decode(bytes){
   directory.handlers.iter().any(|handler|
    handler.message_id==patch.message_id
   )
  }else{
   let contract=AsyncActorSnapshotContract::decode(bytes).map_err(|e|
    Error::Async(format!("invalid async contract for patch: {e:?}"))
   )?;
   contract.message_id==patch.message_id
  };
  if !permitted{return Err(Error::InvalidSchema);}
 }
 Ok(Some(entry.bytes.clone()))
}
/// A correctly signed release can still carry an internally
/// inconsistent routing catalogue. Reject overlap across the sync
/// MessageCatalog and async directory before loading any native DLL.
fn require_disjoint_handler_ids(
 catalog:Option<&MessageCatalog>,async_bytes:Option<&[u8]>
)->Result<(),Error>{
 let (Some(catalog),Some(bytes))=(catalog,async_bytes) else{return Ok(());};
 let mut ids=std::collections::HashSet::new();
 if let Ok(directory)=AsyncActorDirectory::decode(bytes){
  ids.extend(directory.handlers.into_iter().map(|handler|handler.message_id));
 }else{
  let contract=AsyncActorSnapshotContract::decode(bytes)
   .map_err(|e|Error::Async(format!(
    "invalid authenticated async routing metadata: {e:?}"
   )))?;
  ids.insert(contract.message_id);
 }
 for handler in &catalog.messages{
  if ids.contains(&handler.id){
   return Err(Error::Async(format!(
    "ambiguous signed sync/async Actor Handler ID: {}",handler.id
   )));
  }
 }
 Ok(())
}
fn async_commit_message_id(message:&Value)->Result<u32,Error>{
 let Value::Record(fields)=message else{return Err(Error::InvalidSchema);};
 let Some(Value::U64(id))=fields.get(&0) else{
  return Err(Error::InvalidSchema);
 };
 let id=u32::try_from(*id).map_err(|_|Error::InvalidSchema)?;
 if id==0{return Err(Error::InvalidSchema);}
 Ok(id)
}
fn ticket_matches_release(ticket:&StateTicket,id:[u8;32],schema:&Schema)->bool{
 ticket.revision>0&&ticket.release_id==id&&
 ticket.actor_type_id==schema.type_id&&
 ticket.schema_version==schema.version
}
fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|e|e.into_inner())
}
#[derive(Debug,Clone,PartialEq,Eq)]
pub enum Error{
 InvalidTarget,InvalidAbi,NotPrepared,NotActive,
 DuplicateRelease,RetainedCapacity,RollbackForbidden,
 InvalidSchema,Package(String),Cache(String),Load(String),Counter(String),Lifecycle(String),Wire(String),Async(String),Guest(GuestError),
 Migration(String),Batch(GuestBatchError),
}
impl From<GuestError> for Error{fn from(err:GuestError)->Self{Self::Guest(err)}}
impl From<GuestBatchError> for Error{fn from(err:GuestBatchError)->Self{Self::Batch(err)}}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct ReleaseInfo{
 pub release_id:[u8;32],pub version:u64,pub release_counter:u64,
 pub state_schema:u32,pub active:bool,
}
struct Prepared{
 info:ReleaseInfo,
 code:Arc<CodeImage>,
 program:Arc<GuestProgram>,
 catalog:Option<MessageCatalog>,
 /// Canonical bytes read from the VerifiedBundle; never an unsigned
 /// sidecar or runtime-supplied pointer.
 async_contract:Option<Vec<u8>>,
 async_patch:Option<Vec<u8>>,
 migration_source:Option<Arc<GuestActorSource>>,
}
fn verified_guest_source(verified:&VerifiedBundle,schema:&Schema,catalog:Option<&MessageCatalog>,
 async_contract:Option<&[u8]>,
)->Result<Option<Arc<GuestActorSource>>,Error>{
 let entries=&verified.bundle().entries;
 let (source,file)=match (entries.get(cel_arb::GUEST_ACTOR_SOURCE),entries.get(cel_arb::GUEST_ACTOR_SOURCE_NAME)){
  (None,None)=>return Ok(None),
  (Some(source),Some(file)) if source.kind==2&&file.kind==2
   &&!source.bytes.is_empty()
   &&!file.bytes.is_empty()&&file.bytes.len()<=1024=>(source,file),
  _=>return Err(Error::InvalidSchema),
 };
 let manifest=std::str::from_utf8(&verified.bundle().manifest).map_err(|_|Error::InvalidSchema)?;
 let mut lines=manifest.lines();
 let name=lines.next().and_then(|line|line.strip_prefix("actor=")).ok_or(Error::InvalidSchema)?;
 let version=lines.next().and_then(|line|line.strip_prefix("version="))
  .and_then(|version|version.parse::<u32>().ok()).ok_or(Error::InvalidSchema)?;
 let profile=lines.next().and_then(|line|line.strip_prefix("profile=")).ok_or(Error::InvalidSchema)?;
 if lines.next().is_some()||version!=schema.version{return Err(Error::InvalidSchema);}
 let text=std::str::from_utf8(&source.bytes).map_err(|_|Error::InvalidSchema)?;
 let file=std::str::from_utf8(&file.bytes).map_err(|_|Error::InvalidSchema)?;
 let source=GuestActorSource::compile(text,file,name,profile,version)
  .map_err(|error|Error::Migration(format!("{error:?}")))?;
 source.verify_contract(schema,catalog,async_contract).map_err(|error|Error::Migration(format!("{error:?}")))?;
 if let Some(initial)=entries.get("metadata/initial-state.bin"){
  if initial.kind!=2||decode(&initial.bytes).ok()!=schema.materialize(&Value::Record(BTreeMap::new())).ok(){
   return Err(Error::InvalidSchema);
  }
 }
 Ok(Some(Arc::new(source)))
}
struct State{
 highest_release_counter:u64,
 active:Option<[u8;32]>,
 images:BTreeMap<[u8;32],Prepared>,
 catalog_epoch:u64,
}
impl State{
 fn active_catalogs(&self)->Vec<MessageCatalog>{
  self.images.values().filter_map(|entry|entry.catalog.clone()).collect()
 }
}
/// Collect only unreferenced inactive programs while holding the
/// release-state mutex. CALLER MUST destroy the detached entries outside
/// that mutex: handler/drop-glue destruction may reenter this manager.
fn detach_retired(state:&mut State,lifetimes:&ResidencyRegistry)
 ->(Vec<[u8;32]>,Vec<Prepared>){
 let stale:Vec<[u8;32]>=state.images.iter()
  .filter(|(id,entry)|{
   Some(**id)!=state.active&&Arc::strong_count(&entry.program)==1&&
    lifetimes.pins(**id).ok()==Some(0)
  }).map(|(id,_)|*id).collect();
 let detached=stale.iter()
  .filter_map(|id|state.images.remove(id)).collect::<Vec<_>>();
 (stale,detached)
}
pub struct ReleaseManager{
 cache:ImageCache,
 counter:CounterJournal,
 lifetimes:ResidencyRegistry,
 wire_registry:Arc<WireRegistry>,
 keys:HashMap<String,VerifyingKey>,
 target:String,
 max_retained:usize,
 async_admission:AsyncAdmission,
 effect_admission:EffectAdmission,
 activation_lock:Mutex<()>,
 state:Mutex<State>,
}
impl ReleaseManager{
 pub fn open(
  private_cache:&Path,
  keys:HashMap<String,VerifyingKey>,
  target:String,
  initial_min_counter:u64,
  max_retained:usize,
 )->Result<Self,Error>{
  if keys.is_empty()||target.is_empty()||max_retained==0{
   return Err(Error::InvalidTarget);
  }
  let cache=ImageCache::open(private_cache).map_err(|e|Error::Cache(format!("{e:?}")))?;
  let counter=CounterJournal::open(&cache.root().join("release.counterlog"))
   .map_err(|e|Error::Counter(format!("{e:?}")))?;
  let lower_bound=initial_min_counter.max(counter.highest());
  // Native request_id embeds a u32 instance. Store a separate
  // crash-replayed high-water journal under the private release cache
  // BEFORE admitting any native Async Actor. Reservations are batched;
  // an unclean restart skips unused IDs from the last synced block.
  let async_journal=CounterJournal::open(
   &cache.root().join("actor-async-instances.counterlog")
  ).map_err(|e|Error::Counter(format!("Actor instance journal: {e:?}")))?;
  let async_admission=AsyncAdmission::durable(async_journal,1024,32)
   .map_err(|e|Error::Counter(format!("Actor instance allocator: {e:?}")))?;
  Ok(Self{
   cache,counter,lifetimes:ResidencyRegistry::new(),
   wire_registry:Arc::new(WireRegistry::new()),keys,target,max_retained,
   async_admission,
   effect_admission:EffectAdmission::new(4096,64)
    .expect("nonzero native Actor Effect limits"),
   activation_lock:Mutex::new(()),
   state:Mutex::new(State{
    highest_release_counter:lower_bound,active:None,
    images:BTreeMap::new(),catalog_epoch:0,
   }),
  })
 }
 /// Configure bounded Host Actor async admission. Includes mailbox-pending
 /// snapshots and running native continuations, not standalone legacy
 /// spawn_native_async operations. Existing admissions remain in flight.
 pub fn set_actor_async_limits(
  &self,max_global:usize,max_per_actor:usize
 )->Result<(),AdmissionError>{
  self.async_admission.set_limits(max_global,max_per_actor)
 }
 pub fn actor_async_stats(&self)->AdmissionStats{
  self.async_admission.stats()
 }
 /// Limits count queued and running blocking Effect callbacks admitted
 /// through the signed Actor offload path. A callback that launches
 /// detached I/O must independently account for that external lifetime.
 pub fn set_actor_effect_limits(
  &self,max_global:usize,max_per_actor:usize
 )->Result<(),EffectLimitError>{
  self.effect_admission.set_limits(max_global,max_per_actor)
 }
 pub fn actor_effect_stats(&self)->EffectStats{
  self.effect_admission.stats()
 }
 /// Verification happens before native images are written to the staging
 /// directory. OS loading *may execute library constructors*, so the signer
 /// and entire dependency closure MUST be trusted before calling prepare.
 pub fn prepare(
  &self,bytes:&[u8],module_path:&str,code_version:u64,schema:Schema,
 )->Result<[u8;32],Error>{
  schema.validate_definition().map_err(|_|Error::InvalidSchema)?;
  let lower_bound=lock(&self.state).highest_release_counter;
  let verified=verify(bytes,&self.keys,lower_bound)
   .map_err(|e|Error::Package(format!("{e:?}")))?;
  if verified.bundle().target!=self.target{return Err(Error::InvalidTarget);}
  if verified.bundle().abi_major!=1{return Err(Error::InvalidAbi);}
  // Catalog is part of the signed ARB. It is never read from an arbitrary
  // filesystem sidecar when preparing a native release.
  let catalog=match verified.bundle().entries.get("metadata/message-catalog.bin"){
   Some(entry)=>{
    if entry.kind!=2{return Err(Error::InvalidSchema);}
    let decoded=MessageCatalog::decode(&entry.bytes)
     .map_err(|e|Error::Wire(format!("{e:?}")))?;
    if decoded.actor_type_id!=schema.type_id||decoded.version!=schema.version{
     return Err(Error::InvalidSchema);
    }
    Some(decoded)
   }
   None=>None, // Legacy handwritten native modules do not carry a catalog.
  };
  // Manifest routing authorization depends on the Ed25519-verified
  // ARB entry set, never on a loose file or caller-supplied bytes.
  let async_contract=verified_async_contract(&verified,&schema)?;
  require_disjoint_handler_ids(catalog.as_ref(),async_contract.as_deref())?;
  let async_patch=verified_async_state_patch(
   &verified,&schema,async_contract.as_deref()
  )?;
  let migration_source=verified_guest_source(&verified,&schema,catalog.as_ref(),async_contract.as_deref())?;
  let release_id=verified.release_id();
  let (prevalidated_epoch,prevalidated_registry)={
   let state=lock(&self.state);
   if state.images.contains_key(&release_id)||
    self.lifetimes.contains(release_id){
    return Err(Error::DuplicateRelease);
   }
   if state.images.len()>=self.max_retained{return Err(Error::RetainedCapacity);}
   if state.images.values().any(|entry|entry.info.version==code_version){
    return Err(Error::DuplicateRelease);
   }
   let epoch=state.catalog_epoch;
   let mut proposed=if catalog.is_some(){Some(state.active_catalogs())}else{None};
   drop(state);
   let registry=if let (Some(catalog),Some(proposed))=(&catalog,&mut proposed){
    proposed.push(catalog.clone());
    Some(WireRegistry::from_catalogs(proposed)
     .map_err(|e|Error::Wire(format!("{e:?}")))?)
   }else{None};
   (epoch,registry)
  };
  let staged=self.cache.stage(&verified,module_path,&self.target)
   .map_err(|e|Error::Cache(format!("{e:?}")))?;
  // SAFETY: the caller has provisioned trusted signer keys and protected the
  // private cache. Production additionally requires dependency validation
  // and no untrusted writers on any ancestor of the loaded image path.
  let code=unsafe{
   cel_loader::image_from_trusted_native(
    code_version,release_id,schema.version,schema.type_id,&staged.path,staged.sha256
   )
  }.map_err(|e|Error::Load(format!("{e:?}")))?;
  if async_contract.is_some(){
   let native=code.resource::<cel_loader::NativeCode>()
    .ok_or_else(||Error::Load("CodeImage lacks native library".into()))?;
   // SAFETY: at this point the complete ARB and native DLL/SO were
   // authenticated and loaded from the private trusted staging area.
   // The entry table stays borrowed for this call, under CodeImage.
   let compatible=unsafe{native.with_async_v1(|table|{
    table.state_schema==code.state_schema&&
     table.state_type_lo==schema.type_id as u64&&
     table.state_type_hi==(schema.type_id>>64) as u64
   })}.map_err(|e|Error::Load(format!(
    "signed Async Actor manifest requires GuestAsyncV1: {e:?}"
   )))?;
   if !compatible{return Err(Error::InvalidAbi);}
  }
  let program=cel_native_adapter::make_native_program(Arc::clone(&code),schema)
   .map_err(Error::Guest)?;
  let info=ReleaseInfo{
   release_id,version:code_version,release_counter:verified.release_counter(),
   state_schema:code.state_schema,active:false,
  };
  let mut state=lock(&self.state);
  // If an update interleaved with prepare, reject a stale release here.
  if info.release_counter<state.highest_release_counter{return Err(Error::RollbackForbidden);}
  if state.images.contains_key(&release_id)||
   self.lifetimes.contains(release_id)||
   state.images.values().any(|entry|entry.info.version==code_version){
   return Err(Error::DuplicateRelease);
  }
  if state.images.len()>=self.max_retained{return Err(Error::RetainedCapacity);}
  // Race recheck: another release may have been staged while this dynamic
  // library was loading. Publish a COMPLETE wire registry snapshot together
  // with the admission of the new native CodeImage.
  // Construct and validate a COMPLETE replacement directory before
  // any externally visible publication. Never install a new catalog
  // ahead of the CodeImage that contains its implementation.
  let ready=if let Some(catalog)=&catalog{
   let registry=if state.catalog_epoch==prevalidated_epoch{
    prevalidated_registry.expect("prevalidated wire registry")
   }else{
    let mut proposed=state.active_catalogs();
    proposed.push(catalog.clone());
    WireRegistry::from_catalogs(&proposed)
     .map_err(|e|Error::Wire(format!("{e:?}")))?
   };
   Some(registry)
  }else{None};
  // After this fallible register, all remaining operations are locally
  // infallible: publish code first, then atomically swap the prevalidated
  // wire directory. If register fails, no schema has escaped.
  self.lifetimes.register(Arc::clone(&code))
   .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
  state.images.insert(release_id,Prepared{
   info,code,program,catalog,async_contract,async_patch,migration_source
  });
  if let Some(registry)=ready{
   self.wire_registry.install_prevalidated(registry);
   state.catalog_epoch=state.catalog_epoch.wrapping_add(1);
  }
  Ok(release_id)
 }
 /// Access the canonical post-await patch ONLY from this prepared
 /// signed CodeImage. Its original identity and message ID must still
 /// match when the Actor commits with the original StateTicket.
 pub fn signed_async_state_patch(
  &self,id:[u8;32],message_id:u32
 )->Result<(Schema,AsyncStatePatchPlan),Error>{
  let state=lock(&self.state);
  let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
  let bytes=entry.async_patch.as_deref().ok_or_else(||Error::Async(
   "release has no signed Actor state patch".into()
  ))?;
  let schema=entry.program.schema.clone();
  let patch=if let Ok(directory)=AsyncStatePatchDirectory::decode(
   bytes,&schema
  ){
   directory.select(message_id).cloned()
    .ok_or(Error::InvalidSchema)?
  }else{
   AsyncStatePatchPlan::decode(bytes,&schema).map_err(|e|
    Error::Async(format!("signed state patch validation: {e:?}"))
   )?
  };
  if patch.message_id!=message_id{return Err(Error::InvalidSchema);}
  Ok((schema,patch))
 }
 /// Poll the original Actor async continuation and construct its
 /// candidate from a VERIFIED signed patch. No mapper sidecars and
 /// no second native Effect evaluation. One original-ticket mailbox
 /// CAS either commits or reports a state/version conflict.
 pub fn poll_actor_async_patch(
  &self,session:&mut AsyncCommitSession,message_id:u32
 )->Result<CommitProgress,Error>{
  if session.handler_id()==0||session.handler_id()!=message_id{
   return Err(Error::InvalidSchema);
  }
  if !session.needs_mapper(){
   return session.poll_with(|_,_|unreachable!("completed native result"))
    .map_err(|error|Error::Async(format!("post-await Actor CAS: {error:?}")));
  }
  let (schema,patch)=self.signed_async_state_patch(
   session.ticket().release_id,message_id
  )?;
  if session.ticket().actor_type_id!=patch.actor_type_id||
     session.ticket().schema_version!=patch.schema_version{
   return Err(Error::InvalidSchema);
  }
  session.poll_with_patch(&patch,&schema).map_err(|e|
   Error::Async(format!("post-await Actor CAS: {e:?}"))
  )
 }
 /// Shared, atomically refreshed directory built ONLY from verified ARB
 /// catalogs. Existing Actor message turns adapt using a snapshot protected
 /// by the ProgramCell migration lock.
 pub fn wire_registry(&self)->Arc<WireRegistry>{Arc::clone(&self.wire_registry)}
 /// Publish the default image for future Actors. Existing Actors are unchanged.
 pub fn activate(&self,id:[u8;32])->Result<Arc<GuestProgram>,Error>{
  let _activate_guard=lock(&self.activation_lock);
  let (counter,program)={
   let state=lock(&self.state);
   let release=state.images.get(&id).ok_or(Error::NotPrepared)?;
   if release.info.release_counter<state.highest_release_counter||
    (state.active.is_some()&&state.active!=Some(id)&&
     release.info.release_counter<=state.highest_release_counter){
    return Err(Error::RollbackForbidden);
   }
   (release.info.release_counter,Arc::clone(&release.program))
  };
  // Crash-consistency barrier: persist the release floor OUTSIDE self.state
  // before publishing the active version. Failed persistence rejects activate.
  self.counter.advance(counter)
   .map_err(|e|Error::Counter(format!("{e:?}")))?;
  let mut state=lock(&self.state);
  if !state.images.contains_key(&id){return Err(Error::NotPrepared);}
  state.highest_release_counter=state.highest_release_counter.max(counter);
  state.active=Some(id);
  Ok(program)
 }
 /// High water mark is persisted in an append-only chained journal.
 /// Against adversarial disk rollback, a TPM/external monotonic store is needed.
 pub fn release_floor(&self)->u64{lock(&self.state).highest_release_counter}
 pub fn active(&self)->Option<Arc<GuestProgram>>{
  let state=lock(&self.state);
  state.active.and_then(|id|state.images.get(&id).map(|p|Arc::clone(&p.program)))
 }
 pub fn list(&self)->Vec<ReleaseInfo>{
  let state=lock(&self.state);
  state.images.values().map(|entry|{
   let mut info=entry.info.clone();
   info.active=state.active==Some(info.release_id);
   info
  }).collect()
 }
 /// Migrate a single Actor at a serialized message boundary. A migration
 /// failure retains its old version and state; this does not roll back earlier
 /// successfully migrated Actors or any business external side effects.
 pub fn migrate_actor(
  &self,actor:&VersionedActorRef,id:[u8;32]
 )->Result<(),Error>{
  let (program,code,explicit)={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   (Arc::clone(&entry.program),Arc::clone(&entry.code),
    entry.migration_source.as_ref().is_some_and(|source|source.has_code_change()))
  };
  if explicit{return self.migrate_actor_group(&[actor],id,Duration::from_secs(30));}
  let _migration_guard=self.lifetimes.pin(id,RetainReason::Handler)
   .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
  actor.migrate(program,move|old|
   cel_native_adapter::migrate_native(&code,old)
  ).map_err(Error::Guest)
 }
 /// Migrate live Actors to a prepared, active signed GuestV1 release.
 /// All callbacks and state validation finish before the group is committed.
 /// Call from a management thread while async commit pollers remain running.
 pub fn migrate_actor_group(
  &self,actors:&[&VersionedActorRef],id:[u8;32],timeout:Duration,
 )->Result<(),Error>{
  let deadline=Instant::now().checked_add(timeout).ok_or(GuestBatchError::TimedOut)?;
  let (target,target_source)={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let source=entry.migration_source.clone().ok_or_else(||
    Error::Migration("target ARB has no signed GuestV1 Actor source".into()))?;
   (Arc::clone(&entry.program),source)
  };
  let batch=GuestActorBatch::acquire(actors,deadline)?;
  let result=(||{
   let snapshots=batch.snapshots()?;
   if snapshots.iter().all(|snapshot|Arc::ptr_eq(&snapshot.program,&target)){
    return Ok(());
   }
   let previous={
    let state=lock(&self.state);
    snapshots.iter().map(|snapshot|{
     let entry=state.images.get(&snapshot.ticket.release_id).ok_or(Error::NotPrepared)?;
     if !Arc::ptr_eq(&entry.program,&snapshot.program){return Err(Error::InvalidSchema);}
     entry.migration_source.clone().ok_or_else(||
      Error::Migration("running ARB has no signed GuestV1 Actor source".into()))
    }).collect::<Result<Vec<_>,_>>()?
   };
   const MAX_STAGED_BATCH_BYTES:usize=64*1024*1024;
   let mut budget=eval::Options{deadline:Some(deadline),max_output_bytes:MAX_STAGED_BATCH_BYTES,..Default::default()};
   let mut plans=HashMap::new();
   let mut candidates=Vec::with_capacity(snapshots.len());
   let mut bytes=0usize;
   for ((actor,snapshot),old) in actors.iter().zip(&snapshots).zip(&previous){
    if Instant::now()>=deadline{return Err(GuestBatchError::TimedOut.into());}
    let map_error=|error|Error::Migration(format!("Actor {:?}: {error:?}",actor.id()));
    let plan=match plans.entry(snapshot.ticket.release_id){
     std::collections::hash_map::Entry::Occupied(entry)=>entry.into_mut(),
     std::collections::hash_map::Entry::Vacant(entry)=>entry.insert(target_source.migration_from(old).map_err(map_error)?),
    };
    let value=decode(&snapshot.ticket.snapshot).map_err(GuestError::Schema)?;
    let candidate=plan.apply(&value,&mut budget).map_err(map_error)?;
    bytes=bytes.checked_add(cel_schema::encoded_size(&candidate).map_err(GuestError::Schema)?)
     .filter(|&total|total<=MAX_STAGED_BATCH_BYTES)
     .ok_or_else(||Error::Migration("GuestV1 batch exceeds staged state budget".into()))?;
    candidates.push(candidate);
   }
   {
    let state=lock(&self.state);
    if state.active!=Some(id){return Err(Error::NotActive);}
   }
   Ok(batch.commit_compatible(&target,&snapshots,candidates,deadline)?)
  })();
  // Even failed preparation reopens the original mailbox queue.
  let resumed=batch.resume();
  result.and(resumed.map(|_|()).map_err(Into::into))
 }
 /// Start the RESTRICTED interpreted .cer continuation plan using a signed
 /// release's CodeImage, retaining the classified native image pin until the
 /// frame finishes or is cancelled. This is not native async GuestV1 execution.
 /// New work starts only on the active release; existing in-flight frames
 /// retain the old release and continue across default version switches.
 pub fn spawn_interpreted_async<F>(
  &self,runtime:&Runtime,id:[u8;32],plan:Arc<ContinuationPlan>,
  instance:u32,arguments:Vec<Value>,mailbox_capacity:usize,
  budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let pin={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?
  };
  cel_async_host::spawn_pinned(runtime,pin,plan,instance,arguments,
   mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Explicit message-to-async admission for a versioned Actor.
 /// The Actor snapshot and release are captured under one ProgramCell
 /// lock. This route does not block its scheduler worker, mutate Actor
 /// state, or infer a new global default CodeImage. The signed directory
 /// chooses the async Handler by the canonical message ID.
 pub fn spawn_actor_async_message<F>(
  &self,runtime:&Runtime,actor:&VersionedActorRef,message:&Value,
  instance:u32,mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let ticket=actor.snapshot_ticket().map_err(Error::Guest)?;
  let id=actor.id();
  let handle=ActorHandle{slot:id.slot,generation:id.generation};
  self.spawn_native_actor_snapshot(
   runtime,ticket.release_id,handle,&ticket,message,
   instance,mailbox_capacity,budget,effect
  )
 }
 /// Start an async Actor Handler with a retained state ticket and
 /// return a NONBLOCKING mailbox-commit coordinator. The same ticket
 /// drives the native START and, if the application chooses a
 /// candidate state, the eventual Actor mailbox CAS after await.
 ///
 /// Call AsyncCommitSession::poll_with from a Host poller. Its mapper
 /// consumes the finished canonical result once and constructs a
 /// candidate state outside the Actor worker; a full mailbox keeps
 /// that candidate for subsequent admission attempts.
 ///
 /// Never start an async task from one ticket and later re-snapshot
 /// another ticket: doing so could commit stale work as current state.
 pub fn spawn_actor_async_message_for_commit<F>(
  &self,runtime:&Runtime,actor:&VersionedActorRef,message:&Value,
  instance:u32,mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncCommitSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let handler_id=async_commit_message_id(message)?;
  let ticket=actor.snapshot_ticket().map_err(Error::Guest)?;
  let lease=actor.try_begin_async_commit(&ticket)?.ok_or(GuestBatchError::Busy)?;
  let id=actor.id();
  let handle=ActorHandle{slot:id.slot,generation:id.generation};
  let session=self.spawn_native_actor_snapshot(
   runtime,ticket.release_id,handle,&ticket,message,
   instance,mailbox_capacity,budget,effect
  )?;
  Ok(AsyncCommitSession::new(actor.clone(),ticket,session,handler_id,lease))
 }
 /// Allocation-safe direct Host start. Prefer the mailbox-ordered
 /// route_actor_message for normal Actor ingress: this compatibility
 /// API snapshots the Actor at call time, ahead of queued messages.
 /// The instance ID is durable and allocated before native spawn.
 /// The permit remains in AsyncHost's effect capture until the native
 /// Actor is terminal, not until the caller drops its result receiver.
 pub fn spawn_actor_async_message_allocated<F>(
  &self,runtime:&Runtime,actor:&VersionedActorRef,message:&Value,
  mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<(u32,AsyncSession),Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let permit=self.async_admission.reserve(actor.id())
   .map_err(|e|Error::Async(format!("Actor async admission: {e:?}")))?;
  let instance=permit.instance();
  let guarded=move |request,reply|{
   let _keep=&permit;
   effect(request,reply);
  };
  let session=self.spawn_actor_async_message(
   runtime,actor,message,instance,mailbox_capacity,budget,guarded
  )?;
  let session=actor_router::link_parent_exit(actor,session)?;
  Ok((instance,session))
 }
 /// Allocation-safe direct post-await CAS start. The continuation
 /// and original StateTicket belong to the same release and each
 /// callback's quota stays held until native terminal cleanup.
 pub fn spawn_actor_async_message_for_commit_allocated<F>(
  &self,runtime:&Runtime,actor:&VersionedActorRef,message:&Value,
  mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<(u32,AsyncCommitSession),Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let permit=self.async_admission.reserve(actor.id())
   .map_err(|e|Error::Async(format!("Actor async admission: {e:?}")))?;
  let instance=permit.instance();
  let guarded=move |request,reply|{
   let _keep=&permit;
   effect(request,reply);
  };
  let handler_id=async_commit_message_id(message)?;
  let ticket=actor.snapshot_ticket().map_err(Error::Guest)?;
  let lease=actor.try_begin_async_commit(&ticket)?.ok_or(GuestBatchError::Busy)?;
  let id=actor.id();
  let handle=ActorHandle{slot:id.slot,generation:id.generation};
  let session=self.spawn_native_actor_snapshot(
   runtime,ticket.release_id,handle,&ticket,message,
   instance,mailbox_capacity,budget,guarded
  )?;
  let session=actor_router::link_parent_exit(actor,session)?;
  Ok((instance,AsyncCommitSession::new(
   actor.clone(),ticket,session,handler_id,lease
  )))
 }
 /// Actor-local release identity, not global DEFAULT activation,
 /// is authoritative for an already-running Actor. A still-prepared
 /// old release can continue serving old Actors after a new default
 /// release is activated, until migration and quiescent retirement.
 /// Spawn a read-only, LLVM-native Actor async Handler from an
 /// atomic Actor StateTicket and a release-attached snapshot manifest.
 ///
 /// The prepared release AND the Actor snapshot ticket must identify
 /// this exact release, even when it is no longer the default active
 /// version. This is intentional fail-closed behavior: an old Actor
 /// state must not bind to new code merely because schemas match.
 /// A successfully spawned continuation retains its original
 /// Continuation-classified ImagePin through await/reply/cancel.
 ///
 /// The manifest is read ONLY from the bundle's authenticated
 /// `metadata/actor-async-contract.bin` entry at prepare time.
 /// Unsigned sidecars or caller-supplied manifest bytes are NEVER
 /// accepted by this high-level ReleaseManager API.
 pub fn spawn_native_actor_snapshot<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorHandle,
  ticket:&StateTicket,
  message:&Value,instance:u32,mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let (pin,schema,contract)={
   let state=lock(&self.state);
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let schema=entry.program.schema.clone();
   if !ticket_matches_release(ticket,id,&schema){
    return Err(Error::Async("Actor state ticket release/type/schema mismatch".into()));
   }
   // Only verified ARB metadata may authorize a GuestAsyncV1
   // handler. A supplied unsigned sidecar cannot change the entry.
   let contract=entry.async_contract.clone().ok_or_else(||
    Error::Async("release has no signed Actor async contract".into())
   )?;
   let pin=self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
   (pin,schema,contract)
  };
  let snapshot=decode(&ticket.snapshot)
   .map_err(|e|Error::Async(format!("Actor snapshot ticket decode: {e:?}")))?;
  cel_async_host::spawn_native_actor_snapshot_pinned(
   runtime,pin,actor,&contract,&schema,instance,
   &snapshot,message,mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Start a native serialized-frame continuation from the currently active
 /// signed DLL/SO. The required cel_guest_async_v1 extension is verified
 /// by the native adapter and the original version remains pinned across
 /// awaiting, cancellation and release switches.
 pub fn spawn_native_async<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorHandle,
  initial_frame:Vec<u8>,mailbox_capacity:usize,
  budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let (pin,type_id)={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let type_id=entry.program.schema.type_id;
   let pin=self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
   (pin,type_id)
  };
  cel_async_host::spawn_native_pinned(runtime,pin,actor,type_id,
   initial_frame,mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Active-only new source Actor with a bounded external effect executor.
 /// All blocking callback work runs off Actor scheduler threads.
 pub fn spawn_interpreted_async_offloaded<F>(
  &self,runtime:&Runtime,id:[u8;32],plan:Arc<ContinuationPlan>,
  instance:u32,args:Vec<Value>,mailbox_capacity:usize,budget:u32,
  pool:EffectHandle,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let pin={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?
  };
  cel_async_host::spawn_pinned_offloaded(runtime,pin,plan,instance,args,
   mailbox_capacity,budget,pool,effect)
  .map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Active-only new signed native Guest with bounded offloaded effects.
 pub fn spawn_native_async_offloaded<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorHandle,
  initial_frame:Vec<u8>,mailbox_capacity:usize,budget:u32,
  pool:EffectHandle,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let (pin,type_id)={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let pin=self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
   (pin,entry.program.schema.type_id)
  };
  cel_async_host::spawn_native_pinned_offloaded(runtime,pin,actor,type_id,
   initial_frame,mailbox_capacity,budget,pool,effect)
  .map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Durable source execution with the same sync-before-dispatch barrier
 /// and a bounded worker pool for external I/O.
 pub fn spawn_durable_interpreted_async_offloaded<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorKey,
  inbox:Arc<DurableInbox>,plan:Arc<ContinuationPlan>,instance:u32,
  args:Vec<Value>,mailbox_capacity:usize,budget:u32,
  pool:EffectHandle,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let pin={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?
  };
  cel_async_host::spawn_durable_pinned_offloaded(
   runtime,pin,actor,inbox,plan,instance,args,
   mailbox_capacity,budget,pool,effect)
  .map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Durable native GuestAsyncV1 execution with a bounded pool.
 /// Only the active signed release can accept NEW work; the Inbox
 /// captures the canonical frame and fsyncs Intent BEFORE queueing effect.
 pub fn spawn_durable_native_async_offloaded<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorKey,
  inbox:Arc<DurableInbox>,handle:ActorHandle,initial_frame:Vec<u8>,
  mailbox_capacity:usize,budget:u32,pool:EffectHandle,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let (pin,type_id)={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let pin=self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
   (pin,entry.program.schema.type_id)
  };
  cel_async_host::spawn_durable_native_pinned_offloaded(
   runtime,pin,actor,inbox,handle,type_id,initial_frame,
   mailbox_capacity,budget,pool,effect)
  .map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Reattach a previously persisted source continuation against its
 /// ORIGINAL signed release, even when the active default has moved forward.
 /// The old image MUST still be retained; otherwise the signed package must
 /// be verified and re-prepared before restoring its frame.
 pub fn resume_interpreted_async<F>(
  &self,runtime:&Runtime,id:[u8;32],plan:Arc<ContinuationPlan>,
  saved_frame:&[u8],mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let pin={
   let state=lock(&self.state);
   if !state.images.contains_key(&id){return Err(Error::NotPrepared);}
   self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?
  };
  cel_async_host::spawn_restored_pinned(
   runtime,pin,plan,saved_frame,mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Reattach a native pending frame against the original signed CodeImage.
 /// IMPORTANT: the external effect must have been dispatched already, and
 /// the pending request ID must be loaded from an authenticated durable inbox.
 /// Reattaching NEVER executes or submits that effect a second time.
 pub fn resume_native_async<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorHandle,
  saved_frame:Vec<u8>,pending_request_id:u64,
  mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let (pin,type_id)={
   let state=lock(&self.state);
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let type_id=entry.program.schema.type_id;
   let pin=self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
   (pin,type_id)
  };
  cel_async_host::spawn_native_restored_pinned(runtime,pin,actor,type_id,
   saved_frame,pending_request_id,mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Durable new source async invocation. Only the ACTIVE signed release
 /// accepts new work, and the caller must supply a fenced stable ActorKey.
 pub fn spawn_durable_interpreted_async<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorKey,inbox:Arc<DurableInbox>,
  plan:Arc<ContinuationPlan>,instance:u32,arguments:Vec<Value>,
  mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let pin={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?
  };
  cel_async_host::spawn_durable_pinned(runtime,pin,actor,inbox,plan,
   instance,arguments,mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Durable new native GuestAsyncV1 invocation under the ACTIVE signed
 /// CodeImage. The frame is fsynced before its effect is dispatched.
 pub fn spawn_durable_native_async<F>(
  &self,runtime:&Runtime,id:[u8;32],durable_actor:ActorKey,
  inbox:Arc<DurableInbox>,handle:ActorHandle,initial_frame:Vec<u8>,
  mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let (pin,type_id)={
   let state=lock(&self.state);
   if state.active!=Some(id){return Err(Error::NotActive);}
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let pin=self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
   (pin,entry.program.schema.type_id)
  };
  cel_async_host::spawn_durable_native_pinned(runtime,pin,durable_actor,
   inbox,handle,type_id,initial_frame,mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Reattach a prior WAITING frame from a still-retained signed release.
 /// Only an authenticated durable ActorKey + Inbox can restore its result.
 /// New code activation does not reinterpret the old frame.
 pub fn resume_durable_interpreted_async<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorKey,inbox:Arc<DurableInbox>,
  plan:Arc<ContinuationPlan>,saved_frame:&[u8],
  mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let pin={
   let state=lock(&self.state);
   if !state.images.contains_key(&id){return Err(Error::NotPrepared);}
   self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?
  };
  cel_async_host::spawn_durable_restored_pinned(runtime,pin,actor,inbox,
   plan,saved_frame,mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 pub fn resume_durable_native_async<F>(
  &self,runtime:&Runtime,id:[u8;32],actor:ActorKey,inbox:Arc<DurableInbox>,
  handle:ActorHandle,saved_frame:Vec<u8>,pending_request_id:u64,
  mailbox_capacity:usize,budget:u32,effect:F,
 )->Result<AsyncSession,Error>
 where F:Fn(AwaitRequest,ReplyPort)+Send+'static{
  let (pin,type_id)={
   let state=lock(&self.state);
   let entry=state.images.get(&id).ok_or(Error::NotPrepared)?;
   let pin=self.lifetimes.pin(id,RetainReason::Continuation)
    .map_err(|e|Error::Lifecycle(format!("{e:?}")))?;
   (pin,entry.program.schema.type_id)
  };
  cel_async_host::spawn_durable_native_restored_pinned(
   runtime,pin,actor,inbox,handle,type_id,saved_frame,pending_request_id,
   mailbox_capacity,budget,effect
  ).map_err(|e|Error::Async(format!("{e:?}")))
 }
 /// Every native callback, guest destructor, frame, timer and OS operation
 /// must carry a guard until final completion or destruction.
 pub fn pin_code(&self,id:[u8;32],reason:RetainReason)->Result<ImagePin,Error>{
  let state=lock(&self.state);
  if !state.images.contains_key(&id){return Err(Error::NotPrepared);}
  self.lifetimes.pin(id,reason).map_err(|e|Error::Lifecycle(format!("{e:?}")))
 }
 /// Register a Host-mediated native callback against a PREPARED signed
 /// release. Pin and release retirement share the ReleaseManager lock:
 /// an old image cannot be retired between admission and registration.
 /// The registry then holds the Callback pin until unregister and every
 /// in-flight invocation/result have finished. Never hand raw pointers
 /// directly to external C APIs without an independent Host trampoline.
 pub fn register_callback<F>(
  &self,id:[u8;32],registry:&CallbackRegistry<F>,callback:F
 )->Result<CallbackId,Error>{
  let pin=self.pin_code(id,RetainReason::Callback)?;
  registry.register(pin,callback)
   .map_err(|error|Error::Lifecycle(format!("{error:?}")))
 }
 pub fn retention_report(&self)->Vec<RetentionReport>{self.lifetimes.report()}
 /// Remove only a non-active release with no Actor program references.
 /// Guest code itself remains loaded until the last CodeImage handle drops.
 /// Untracked raw function pointers violate the guest ABI and remain unsafe.
 pub fn retire_unused(&self)->Vec<[u8;32]>{
  let mut state=lock(&self.state);
  let active=state.active;
  // Detach under the release lock. The retired GuestProgram must not
  // be destroyed before dropping the state guard.
  let (stale,retired)=detach_retired(&mut state,&self.lifetimes);
  let removed_catalog=retired.iter().any(|entry|entry.catalog.is_some());
  if removed_catalog{
   let remaining=state.active_catalogs();
   if let Ok(registry)=WireRegistry::from_catalogs(&remaining){
    self.wire_registry.install_prevalidated(registry);
    state.catalog_epoch=state.catalog_epoch.wrapping_add(1);
   }
  }
  drop(state);
  drop(retired);
  // Registry reclamation also detaches CodeImages under its mutex and
  // invokes native unload/destructor glue only AFTER unlocking.
  for report in self.lifetimes.report(){
   if Some(report.release_id)!=active{
    self.lifetimes.reclaim(report.release_id);
   }
  }
  stale
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use std::sync::atomic::{AtomicBool,Ordering};
 use cel_schema::{Field,Kind};
 #[test]
 fn release_accepts_signed_multi_patch_directory_and_rejects_unknown_handler(){
  use cel_schema::{FieldPatch,PatchOp,PatchInput,Kind};
  use cel_arb::{Bundle,Entry,sign};
  let signer=ed25519_dalek::SigningKey::from_bytes(&[91;32]);
  let keys=HashMap::from([("local".into(),signer.verifying_key())]);
  let schema=Schema{type_id:91,version:2,fields:vec![Field{
   id:1,name:"balance".into(),kind:Kind::U64,
   default:Some(Value::U64(1))
  }]};
  let handler=|id,qualified:&str|{
   AsyncActorSnapshotContract{
    actor_type_id:91,schema_version:2,message_id:id,
    qualified_handler:qualified.to_owned(),
    state_fields:vec![(1,Kind::U64)],
    argument_types:vec![Kind::U64]
   }
  };
  let manifest=AsyncActorDirectory{handlers:vec![
   handler(2,"Bank.Charge"),handler(3,"Bank.Confirm"),
  ]}.encode(&schema).unwrap();
  let patch=|message_id|AsyncStatePatchPlan{
   actor_type_id:91,schema_version:2,message_id,
   result_kind:Kind::U64,changes:vec![FieldPatch{
    id:1,op:PatchOp::Add,input:PatchInput::AsyncResult
   }]
  };
  let make=|patches:Vec<AsyncStatePatchPlan>|{
   let directory=AsyncStatePatchDirectory{patches};
   let encoded=directory.encode(&schema).unwrap();
   Bundle{
    manifest:b"test=multi-patch".to_vec(),
    target:"x86_64-unknown-linux-gnu".into(),abi_major:1,
    entries:BTreeMap::from([
     ("metadata/actor-async-contract.bin".into(),Entry{
      kind:2,bytes:manifest.clone()
     }),
     ("metadata/actor-async-patches.bin".into(),Entry{
      kind:2,bytes:encoded
     }),
    ])
   }
  };
  let package=sign(&make(vec![patch(2),patch(3)]),
   &signer,"local",1).unwrap();
  let verified=verify(&package,&keys,0).unwrap();
  assert!(verified_async_state_patch(
   &verified,&schema,Some(&manifest)
  ).is_ok());
  let invalid=sign(&make(vec![patch(2),patch(7)]),
   &signer,"local",1).unwrap();
  let verified=verify(&invalid,&keys,0).unwrap();
  assert!(verified_async_state_patch(
   &verified,&schema,Some(&manifest)
  ).is_err());
 }
 #[test]
 fn release_accepts_only_signed_and_handler_bound_post_await_patch(){
  use cel_schema::{FieldPatch,PatchOp,PatchInput};
  use cel_arb::{Bundle,Entry,sign};
  let signer=ed25519_dalek::SigningKey::from_bytes(&[66;32]);
  let trust=HashMap::from([("local".into(),signer.verifying_key())]);
  let schema=Schema{type_id:66,version:2,fields:vec![
   Field{id:1,name:"gold".into(),kind:Kind::U64,
    default:Some(Value::U64(0))}
  ]};
  let contract=AsyncActorSnapshotContract{
   actor_type_id:66,schema_version:2,message_id:9,
   qualified_handler:"Bank.Add".into(),
   state_fields:vec![(1,Kind::U64)],
   argument_types:vec![Kind::U64],
  };
  let signed_contract=contract.encode().unwrap();
  let patch=AsyncStatePatchPlan{
   actor_type_id:66,schema_version:2,message_id:9,
   result_kind:Kind::U64,changes:vec![FieldPatch{
    id:1,op:PatchOp::Add,input:PatchInput::AsyncResult
   }]
  };
  let signed_patch=patch.encode(&schema).unwrap();
  let bundle=|include_contract:bool,patch_bytes:Vec<u8>|{
   let mut entries=BTreeMap::new();
   if include_contract{
    entries.insert("metadata/actor-async-contract.bin".into(),
     Entry{kind:2,bytes:signed_contract.clone()});
   }
   entries.insert("metadata/actor-async-patch.bin".into(),
    Entry{kind:2,bytes:patch_bytes});
   Bundle{
    manifest:b"test=patch".to_vec(),
    target:"x86_64-unknown-linux-gnu".into(),abi_major:1,entries
   }
  };
  let bytes=sign(&bundle(true,signed_patch.clone()),&signer,"local",1)
   .unwrap();
  let verified=verify(&bytes,&trust,0).unwrap();
  assert_eq!(
   verified_async_state_patch(&verified,&schema,Some(&signed_contract))
    .unwrap().unwrap(),signed_patch
  );
  // A handler ID not bound by the SAME signed Actor manifest is
  // refused even when its patch bytes are otherwise canonical.
  let mut wrong=patch.clone();wrong.message_id=10;
  let bytes=sign(&bundle(true,wrong.encode(&schema).unwrap()),
   &signer,"local",1).unwrap();
  let verified=verify(&bytes,&trust,0).unwrap();
  assert!(verified_async_state_patch(&verified,&schema,
   Some(&signed_contract)).is_err());
  // A valid signature without the signed async Handler directory
  // cannot authorize state mutation.
  let bytes=sign(&bundle(false,signed_patch),&signer,"local",1).unwrap();
  let verified=verify(&bytes,&trust,0).unwrap();
  assert!(verified_async_state_patch(&verified,&schema,None).is_err());
 }
 #[test]
 fn retirement_never_runs_guest_handler_destructor_under_release_mutex(){
  struct Reenter{
   state:std::sync::Weak<Mutex<State>>,
   dropped:Arc<AtomicBool>,
  }
  impl Drop for Reenter{
   fn drop(&mut self){
    let state=self.state.upgrade().expect("release state alive");
    assert!(lock(&state).images.is_empty(),
     "handler Drop must run outside release-state lock");
    self.dropped.store(true,Ordering::Release);
   }
  }
  let state=Arc::new(Mutex::new(State{
   highest_release_counter:1,active:None,
   images:BTreeMap::new(),catalog_epoch:0
  }));
  let lifetimes=ResidencyRegistry::new();
  let id=[110u8;32];
  let code=Arc::new(CodeImage::new(1,id,1,()));
  lifetimes.register(Arc::clone(&code)).unwrap();
  let dropped=Arc::new(AtomicBool::new(false));
  let probe=Reenter{state:Arc::downgrade(&state),dropped:Arc::clone(&dropped)};
  let program=Arc::new(GuestProgram::new(Arc::clone(&code),
   Schema{type_id:110,version:1,fields:vec![
    Field{id:1,name:"value".into(),kind:Kind::I64,default:None}
   ]},move|_,_,_|{
    let _kept_alive=&probe;
    Ok(Value::Null)
   }
  ).unwrap());
  let extra=Arc::clone(&program);
  lock(&state).images.insert(id,Prepared{
   catalog:None,
   info:ReleaseInfo{release_id:id,version:1,release_counter:1,
    state_schema:1,active:false},
   code,program,async_contract:None,async_patch:None,migration_source:None
  });
  // Outstanding Actor program references must prevent retirement.
  {
   let mut locked=lock(&state);
   let (ids,retired)=detach_retired(&mut locked,&lifetimes);
   assert!(ids.is_empty());
   assert!(retired.is_empty());
  }
  drop(extra);
  let (ids,retired)={
   let mut locked=lock(&state);
   detach_retired(&mut locked,&lifetimes)
  };
  assert_eq!(ids,vec![id]);
  assert!(!dropped.load(Ordering::Acquire));
  drop(retired); // The Reenter destructor takes the SAME state mutex.
  assert!(dropped.load(Ordering::Acquire));
  assert!(lifetimes.reclaim(id));
 }
 #[test]
 fn active_or_pinned_image_must_not_be_detached(){
  let state=Mutex::new(State{
   highest_release_counter:1,active:Some([111u8;32]),
   images:BTreeMap::new(),catalog_epoch:0
  });
  let lifetimes=ResidencyRegistry::new();
  let id=[111u8;32];
  let code=Arc::new(CodeImage::new(1,id,1,()));
  lifetimes.register(Arc::clone(&code)).unwrap();
  let program=Arc::new(GuestProgram::new(Arc::clone(&code),
   Schema{type_id:111,version:1,fields:vec![]},
   |_,_,_|Ok(Value::Null)
  ).unwrap());
  lock(&state).images.insert(id,Prepared{
   catalog:None,
   info:ReleaseInfo{release_id:id,version:1,release_counter:1,
    state_schema:1,active:true},code,program,async_contract:None,async_patch:None,migration_source:None
  });
  assert!(detach_retired(&mut lock(&state),&lifetimes).0.is_empty());
  lock(&state).active=None;
  let pin=lifetimes.pin(id,RetainReason::Callback).unwrap();
  assert!(detach_retired(&mut lock(&state),&lifetimes).0.is_empty());
  drop(pin);
  let (_,detached)=detach_retired(&mut lock(&state),&lifetimes);
  drop(detached);
  assert!(lifetimes.reclaim(id));
 }

 #[test]
 fn actor_async_ticket_admission_preserves_old_release_after_default_switch(){
  let old=[241u8;32];
  let newer=[242u8;32];
  let schema=Schema{type_id:77,version:3,fields:vec![
   Field{id:1,name:"n".into(),kind:Kind::I64,default:Some(Value::I64(0))}
  ]};
  let ticket=StateTicket{
   release_id:old,actor_type_id:77,schema_version:3,
   revision:11,snapshot:cel_schema::encode(
    &Value::Record(BTreeMap::from([(1,Value::I64(9))]))
   ).unwrap(),
  };
  // A global default release switch does not change an old Actor's
  // already committed schema identity or its authorized native code.
  assert!(ticket_matches_release(&ticket,old,&schema));
  assert!(!ticket_matches_release(&ticket,newer,&schema));
  assert!(!ticket_matches_release(&StateTicket{revision:0,..ticket.clone()},
   old,&schema));
  assert!(!ticket_matches_release(&StateTicket{schema_version:4,..ticket.clone()},
   old,&schema));
  assert!(!ticket_matches_release(&StateTicket{actor_type_id:99,..ticket},
   old,&schema));
 }

 #[test]
 fn signed_release_rejects_cross_catalog_sync_async_message_id_conflicts(){
  let schema=Schema{type_id:101,version:3,fields:vec![
   Field{id:1,name:"value".into(),kind:Kind::I64,
    default:Some(Value::I64(0))}
  ]};
  let directory=AsyncActorDirectory{handlers:vec![
   AsyncActorSnapshotContract{
    actor_type_id:101,schema_version:3,message_id:7,
    qualified_handler:"A.Async".into(),
    state_fields:vec![(1,Kind::I64)],argument_types:vec![],
   }
  ]}.encode(&schema).unwrap();
  let sync=MessageCatalog{
   actor_type_id:101,version:3,
   messages:vec![cel_wire::MessageDescriptor{
    id:7,name:"Sync".into(),arguments:vec![],output:Some(Kind::I64),
   }],
  };
  assert!(matches!(
   require_disjoint_handler_ids(Some(&sync),Some(&directory)),
   Err(Error::Async(_))
  ));
  let valid=MessageCatalog{messages:vec![
   cel_wire::MessageDescriptor{
    id:1,name:"Sync".into(),arguments:vec![],output:Some(Kind::I64)
   }
  ],..sync};
  assert_eq!(require_disjoint_handler_ids(Some(&valid),Some(&directory)),Ok(()));
 }
 #[test]
 fn signed_arb_multi_async_directory_is_bound_to_exact_prepared_actor_schema(){
  use ed25519_dalek::SigningKey;
  use cel_arb::{Bundle,Entry,sign};
  let key=SigningKey::from_bytes(&[66u8;32]);
  let trusted=HashMap::from([("release".into(),key.verifying_key())]);
  let schema=Schema{type_id:197,version:3,fields:vec![
   Field{id:1,name:"amount".into(),kind:Kind::U64,
    default:Some(Value::U64(0))}
  ]};
  let new_handler=|id,name:&str|AsyncActorSnapshotContract{
   actor_type_id:197,schema_version:3,message_id:id,
   qualified_handler:format!("Counter.{name}"),
   state_fields:vec![(1,Kind::U64)],argument_types:vec![Kind::U64],
  };
  let directory=AsyncActorDirectory{
   handlers:vec![new_handler(2,"Audit"),new_handler(3,"Quote")]
  };
  let signed_bytes=directory.encode(&schema).unwrap();
  let bundle=Bundle{
   manifest:b"multi async metadata".to_vec(),
   target:"x86_64-unknown-linux-gnu".into(),abi_major:1,
   entries:BTreeMap::from([
    ("metadata/actor-async-contract.bin".into(),Entry{
     kind:2,bytes:signed_bytes.clone()
    })
   ])
  };
  let signed=sign(&bundle,&key,"release",13).unwrap();
  let verified=cel_arb::verify(&signed,&trusted,0).unwrap();
  assert_eq!(verified_async_contract(&verified,&schema).unwrap(),
             Some(signed_bytes.clone()));
  let wrong_schema=Schema{type_id:198,..schema.clone()};
  assert!(verified_async_contract(&verified,&wrong_schema).is_err());
  let mut altered=signed;
  let index=altered.len()-1;
  altered[index]^=0x20;
  assert!(cel_arb::verify(&altered,&trusted,0).is_err());
  let duplicate=AsyncActorDirectory{
   handlers:vec![new_handler(2,"Audit"),new_handler(2,"Quote")]
  };
  assert!(duplicate.encode(&schema).is_err());
 }
 #[test]
 fn signed_async_actor_manifest_is_read_only_from_authenticated_arb(){
  use ed25519_dalek::SigningKey;
  use cel_arb::{Bundle,Entry,sign};
  let key=SigningKey::from_bytes(&[47u8;32]);
  let trusted=HashMap::from([("builder".into(),key.verifying_key())]);
  let schema=Schema{type_id:99,version:2,fields:vec![
   Field{id:1,name:"funds".into(),kind:Kind::U64,
    default:Some(Value::U64(12))}
  ]};
  let manifest=AsyncActorSnapshotContract{
   actor_type_id:99,schema_version:2,message_id:7,
   qualified_handler:"Bank.Fetch".into(),
   state_fields:vec![(1,Kind::U64)],argument_types:vec![Kind::Bool],
  }.encode().unwrap();
  let bundle=Bundle{
   manifest:b"native-async-fixture".to_vec(),
   target:"x86_64-unknown-linux-gnu".into(),abi_major:1,
   entries:BTreeMap::from([
    ("metadata/actor-async-contract.bin".into(),Entry{
     kind:2,bytes:manifest.clone()
    })
   ]),
  };
  let signed=sign(&bundle,&key,"builder",8).unwrap();
  let verified=cel_arb::verify(&signed,&trusted,0).unwrap();
  assert_eq!(verified_async_contract(&verified,&schema).unwrap(),Some(manifest));
  let other=Schema{version:3,..schema};
  assert!(verified_async_contract(&verified,&other).is_err());
  // A single flipped byte invalidates the bundle-level hash/signature.
  let mut tampered=signed.clone();
  let last=tampered.len()-1;
  tampered[last]^=1;
  assert!(cel_arb::verify(&tampered,&trusted,0).is_err());
 }
}
