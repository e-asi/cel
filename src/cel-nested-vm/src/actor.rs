//! Actor admission and state-commit fence for resumable nested SSA.
//! An invocation pins the original CodeImage and source state revision.
//! The result can be published at most once and only if Host state has
//! NOT changed while this task yielded. The VM is responsible for
//! serializing commits under its mailbox/revision CAS.
use std::collections::HashMap;
use std::sync::{Arc,Mutex};
use cel_code_lifetime::CodeImage;
use cel_schema::Value as WireValue;
use celc_actor::nested_contract::{ActorTypeContract,decode_typed,encode_typed};
use celc_actor::nested_plan::lower_actor_plan;
use celc_mir::nested::{Function,Signature};
use celc_mir::sum_layout::Value;
use celc_parser::Program;
use cel_scheduler::SchedulerHandle;
use crate::{Completed,Fault,Poll,Task};
use crate::native::{NativeFrame,NativeTask,NativeEntrypoint};

fn invalid(text:impl Into<String>)->Fault{Fault::InvalidValue(text.into())}
pub(crate) const MAX_INLINE_SCALAR_FIELDS:usize=16;
/// Signed-release metadata EXPECTED by the compiler for exactly one
/// stackless native Handler. This record is not a signature or
/// authorization by itself: the caller must authenticate its provenance.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct NativeHandlerDescriptor{
 pub handler_id:u32,
 pub code_version:u64,
 pub release_id:[u8;32],
 pub state_schema:u32,
 pub actor_type_id:u128,
 pub handler_directory_hash:[u8;32],
 pub symbol:String,
 pub frame_fingerprint:[u8;32],
 pub frame_size:usize,
 pub abi_major:u16,
}
pub const STACKLESS_ABI_MAJOR:u16=1;
#[derive(Clone)]
pub struct ActorPlan{
 pub(crate) contract:Arc<ActorTypeContract>,
 pub(crate) functions:HashMap<u32,Arc<Function>>,
 pub(crate) symbols:HashMap<String,Signature>,
 pub(crate) native_compatible:bool,
 pub(crate) call_program:Arc<HashMap<String,Arc<Function>>>,
 pub(crate) source:Option<Arc<Program>>,
 pub(crate) actor_name:String,
 jit:Arc<crate::resumable_jit::Cache>,
}
impl ActorPlan{
 pub fn compile_source(source:&str,file:&str,actor:&str,version:u32)->Result<Self,Fault>{
  let context=celc_parser::SourceContext{file,synthetic_prefix_bytes:0,snippet:false};
  let (program,_)=celc_parser::parse_source(source,context,&[],&Default::default())
   .map_err(|errors|Fault::InvalidPlan(format!("stackless Actor source: {errors:?}")))?;
  if !program.imports.is_empty(){return Err(Fault::InvalidPlan("stackless Actor source contains unresolved imports".into()));}
  Self::compile(&program,actor,version)
 }
 pub fn compile(program:&Program,actor:&str,version:u32)->Result<Self,Fault>{
  let (contract,functions)=lower_actor_plan(program,actor,version)
   .map_err(|e|Fault::InvalidPlan(e.0))?;
  let mut plan=Self::assemble(contract,functions,actor,true)?;
  plan.source=Some(Arc::new(program.clone()));
  Ok(plan)
 }
 /// Owned state/messages and collection control flow use the cooperative
 /// Cranelift VM profile.
 pub fn compile_vm(program:&Program,actor:&str,version:u32)->Result<Self,Fault>{
  let (contract,functions)=celc_actor::owned_actor::lower_actor_vm_plan(program,actor,version)
   .map_err(|error|Fault::InvalidPlan(error.0))?;
  Self::assemble(contract,functions,actor,false)
 }
 fn assemble(contract:ActorTypeContract,functions:Vec<Function>,actor:&str,native_compatible:bool)->Result<Self,Fault>{
  let symbols=functions.iter().map(|f|
   (f.name.clone(),f.signature.clone())
  ).collect::<HashMap<_,_>>();
  let mut by_id=HashMap::new();
  for handler in &contract.handlers{
   let name=format!("__cel_actor_{}_{}",actor,handler.name);
   let f=functions.iter().find(|f|f.name==name)
    .ok_or_else(||Fault::InvalidPlan("Handler MIR missing".into()))?;
   by_id.insert(handler.id,Arc::new(f.clone()));
  }
  let jit=Arc::new(crate::resumable_jit::Cache::default());
  for function in &functions{
   let vectors=(!native_compatible).then(||celc_mir::vector_liveness::VectorPlan::build(function,None)).flatten();
   jit.get(function,vectors.as_ref())?;
  }
  let call_program=Arc::new(functions.into_iter().map(|function|(function.name.clone(),Arc::new(function))).collect());
  Ok(Self{contract:Arc::new(contract),functions:by_id,symbols,native_compatible,call_program,source:None,actor_name:actor.into(),jit})
 }
 pub fn has_code_change(&self)->bool{
  self.source.as_ref().is_some_and(|source|source.items.iter().any(|item|matches!(item,
   celc_parser::Item::Actor(actor) if actor.name==self.actor_name&&!actor.upgrades.is_empty())))
 }
 pub fn contract(&self)->&ActorTypeContract{&self.contract}
 pub fn handler_mir(&self,id:u32)->Option<&Function>{self.functions.get(&id).map(AsRef::as_ref)}
 pub fn helper_functions(&self)->Vec<&Function>{
  let mut helpers=self.call_program.values().filter(|function|!function.recoverable)
   .map(AsRef::as_ref).collect::<Vec<_>>();
  helpers.sort_by(|left,right|left.name.cmp(&right.name));helpers
 }
 pub(crate) fn require_native_profile(&self)->Result<(),Fault>{
  if self.native_compatible{Ok(())}else{Err(Fault::InvalidPlan(
   "this Actor plan requires the cooperative VM ABI".into()))}
 }
 /// Construct the metadata the verified release manifest must carry.
 /// Caller MUST authenticate its signed counterpart independently.
 pub fn native_descriptor(
  &self,handler_id:u32,image:&CodeImage
 )->Result<NativeHandlerDescriptor,Fault>{
  if image.state_schema!=self.contract.version{
   return Err(Fault::InvalidPlan("native release schema mismatch".into()));
  }
  let machine=self.native_machine(handler_id)?;
  Ok(NativeHandlerDescriptor{
   handler_id,code_version:image.version,
   release_id:image.release_id,state_schema:image.state_schema,
   actor_type_id:self.contract.actor_type_id,
   handler_directory_hash:self.contract.directory_hash,
   symbol:machine.entry_symbol,
   frame_fingerprint:machine.layout.fingerprint,
   frame_size:machine.layout.size,
   abi_major:STACKLESS_ABI_MAJOR,
  })
 }
 /// Compile the exact same Handler MIR that runs in the cooperative
 /// continuation into a separate native stackless entrypoint. The
 /// returned frame layout/fingerprint belongs to this original image.
 pub fn native_machine(
  &self,handler_id:u32
 )->Result<crate::native::NativeStateMachine,Fault>{
  self.require_native_profile()?;
  let f=self.functions.get(&handler_id)
   .ok_or_else(||invalid("unknown native Actor Handler"))?;
  crate::native::native_state_machine(f)
 }
 /// Shared parameter admission, reused by cooperative and signed native
 /// stackless execution. Both engines receive the EXACT SAME typed
 /// Actor state/Handler values and private register ordering.
 fn prepare(
  &self,code:&CodeImage,state:&WireValue,handler_id:u32,
  args:&[Value]
 )->Result<(Arc<Function>,WireValue,Vec<Value>),Fault>{
  if code.state_schema!=self.contract.version{
   return Err(Fault::InvalidPlan("CodeImage state schema version differs".into()));
  }
  let normalized=self.contract.validate_state(state)
   .map_err(|e|invalid(e.0))?;
  let WireValue::Record(fields)=&normalized else{
   return Err(invalid("Actor state is not a record"));
  };
  let handler=self.contract.handlers.iter().find(|h|h.id==handler_id)
   .ok_or_else(||invalid("unknown Actor Handler ID"))?;
  if args.len()!=handler.arguments.len(){
   return Err(invalid("Actor Handler argument count mismatch"));
  }
  let mut parameters=Vec::with_capacity(self.contract.state.len()+args.len());
  for field in &self.contract.state{
   let stored=fields.get(&field.id).ok_or_else(||
    invalid("state field absent after materialization")
   )?;
   parameters.push(decode_typed(&field.shape,stored)
    .map_err(|e|invalid(e.0))?);
  }
  for (arg,field) in args.iter().zip(&handler.arguments){
   encode_typed(&field.shape,arg).map_err(|e|invalid(e.0))?;
   parameters.push(arg.clone());
  }
  let f=Arc::clone(self.functions.get(&handler_id)
   .ok_or_else(||invalid("missing Handler executable"))?);
  Ok((f,normalized,parameters))
 }
 /// Start a cooperative Cranelift Actor invocation.
 pub fn start(
  &self,code:Arc<CodeImage>,state:&WireValue,revision:u64,
  handler_id:u32,args:&[Value]
 )->Result<ActorInvocation,Fault>{
  let (f,normalized,parameters)=self.prepare(&code,state,handler_id,args)?;
  let task=if self.native_compatible{Task::new(code,f,&self.symbols,&parameters)?}
   else{Task::with_functions(code,f,Arc::clone(&self.call_program),&parameters)?};
  crate::lock(&task.machine).jit=Some(Arc::clone(&self.jit));
  Ok(ActorInvocation{
   task,contract:Arc::clone(&self.contract),
   handler_id,revision,original:normalized,
  })
 }
 /// Construct a true native stackless invocation for the same typed
 /// Handler MIR. The native step pointer MUST belong to the code image
 /// and correspond to native_machine(handler_id). Keeping an Arc alone
 /// does not authenticate an arbitrary symbol.
 ///
 /// # Safety
 /// Caller must resolve the exact signature-matched native entrypoint
 /// from the SAME pinned CodeImage and validate its signed metadata.
 pub unsafe fn start_native(
  &self,code:Arc<CodeImage>,state:&WireValue,revision:u64,
  handler_id:u32,args:&[Value],entry:NativeEntrypoint
 )->Result<NativeActorInvocation,Fault>{
  self.require_native_profile()?;
  let (f,normalized,parameters)=self.prepare(&code,state,handler_id,args)?;
  let frame=NativeFrame::new(code,&f,&self.symbols,&parameters)?;
  // Safety: caller establishes the symbol/image binding documented above.
  let task=unsafe{NativeTask::new(frame,entry)};
  Ok(NativeActorInvocation{
   task,contract:Arc::clone(&self.contract),
   handler_id,revision,original:normalized,
  })
 }
}
/// Process-local, revisioned Actor state publication. Each commit is
/// performed while holding one short per-Actor mutex so the comparison
/// and state replacement cannot be separated by another message.
/// There is no database, distributed transaction or durable journal.
/// One lock protects the Actor's type identity, state revision,
/// complete canonical state and active release identity. An additive
/// hot update cannot publish half of its new schema or state.
struct StoredActor{
 type_id:u128,
 schema_version:u32,
 directory_hash:[u8;32],
 revision:u64,
 state:Arc<WireValue>,
 active_image:Option<Arc<CodeImage>>,
}
pub struct ActorStore{state:Mutex<StoredActor>}
impl ActorStore{
 /// Prepare an independent replacement while the caller owns the Actor's
 /// execution lock. No live state changes until the group swaps all stores.
 pub(crate) fn fork_upgrade(&self,old:&ActorTypeContract,new:&ActorTypeContract,image:Arc<CodeImage>)->Result<(Self,usize,u64),Fault>{
  self.fork_migration(old,new,image,|state|old.migrate_state(new,state).map_err(|error|invalid(error.0)))
 }
 pub(crate) fn fork_migration(&self,old:&ActorTypeContract,new:&ActorTypeContract,image:Arc<CodeImage>,
  convert:impl FnOnce(&WireValue)->Result<WireValue,Fault>)->Result<(Self,usize,u64),Fault>{
  let guard=crate::lock(&self.state);Self::check_guard(&guard,old)?;
  let previous=guard.active_image.as_ref().ok_or_else(||invalid("upgrade requires a pinned image"))?;
  Self::check_image(&guard,previous)?;
  if image.state_schema!=new.version||image.version<=previous.version||image.release_id==previous.release_id||guard.revision>u64::MAX-2{return Err(invalid("invalid group upgrade version or revision headroom"));}
  let state=convert(&guard.state)?;
  let bytes=cel_schema::encode(&state).map_err(|error|invalid(format!("group state encoding: {error:?}")))?.len();
  let revision=guard.revision+1;
  Ok((Self{state:Mutex::new(StoredActor{type_id:new.actor_type_id,schema_version:new.version,directory_hash:new.directory_hash,revision,state:Arc::new(state),active_image:Some(image)})},bytes,revision))
 }
 pub(crate) fn new_async_shared(contract:&ActorTypeContract,image:Arc<CodeImage>,initial:Arc<WireValue>)->Result<Self,Fault>{
  if image.state_schema!=contract.version{return Err(invalid("async Actor image schema differs"));}
  Ok(Self{state:Mutex::new(StoredActor{type_id:contract.actor_type_id,schema_version:contract.version,
   directory_hash:contract.directory_hash,revision:0,state:initial,active_image:Some(image)})})
 }
 /// Advance the logical revision when hot state values did not change, avoiding WireValue re-encoding.
 pub(crate) fn commit_async_revision_unchanged(
  &self,contract:&ActorTypeContract,image:&CodeImage,
  revision:u64,revisions:u64,original:&Arc<WireValue>,
 )->Result<u64,Fault>{
  let mut guard=self.state.lock().unwrap_or_else(|error|error.into_inner());
  Self::check_guard(&guard,contract)?;Self::check_image(&guard,image)?;
  if guard.revision!=revision||(!Arc::ptr_eq(&guard.state,original)&&guard.state.as_ref()!=original.as_ref()){
   return Err(invalid("async Actor state/revision changed while waiting"));
  }
  let next_revision=revision.checked_add(revisions).ok_or_else(||invalid("async Actor revision exhausted"))?;
  guard.revision=next_revision;
  Ok(next_revision)
 }
 /// Publish batched hot state and advance the logical revision by each completed batch.
 pub(crate) fn commit_async_state_only(
  &self,contract:&ActorTypeContract,image:&CodeImage,
  revision:u64,revisions:u64,original:Arc<WireValue>,state_values:&[Value],
 )->Result<(),Fault>{
  let mut guard=self.state.lock().unwrap_or_else(|error|error.into_inner());
  Self::check_guard(&guard,contract)?;Self::check_image(&guard,image)?;
  if guard.revision!=revision||(!Arc::ptr_eq(&guard.state,&original)&&guard.state.as_ref()!=original.as_ref()){
   return Err(invalid("async Actor state/revision changed while waiting"));
  }
  let next_revision=revision.checked_add(revisions).ok_or_else(||invalid("async Actor revision exhausted"))?;
  let count=state_values.len();
  if count!=contract.state.len(){return Err(invalid("Actor state field count mismatch"));}
  if count<=4&&contract.state.iter().all(|f|matches!(
   f.shape,celc_mir::sum_layout::ValueShape::I64|celc_mir::sum_layout::ValueShape::U64|celc_mir::sum_layout::ValueShape::Bool
  )){
   let mut encoded=[const{(0u32,WireValue::Null)};4];
   for ((slot,value),field) in encoded.iter_mut().zip(state_values).zip(&contract.state){
    *slot=(field.id,encode_typed(&field.shape,value).map_err(|e|invalid(e.0))?);
   }
   drop(original);
   if let WireValue::Record(fields)=Arc::make_mut(&mut guard.state){
    for (id,wire) in encoded.into_iter().take(count){
     if let Some(slot)=fields.get_mut(&id){*slot=wire;}else{fields.insert(id,wire);}
    }
    guard.revision=next_revision;
    return Ok(());
   }
   return Err(invalid("async Actor state is not a record"));
  }
  let mut fields=std::collections::BTreeMap::new();
  for (field,value) in contract.state.iter().zip(state_values){
   fields.insert(field.id,encode_typed(&field.shape,value).map_err(|e|invalid(e.0))?);
  }
  guard.revision=next_revision;
  let old=std::mem::replace(&mut guard.state,Arc::new(WireValue::Record(fields)));
  drop(guard);drop(old);
  Ok(())
 }
 /// Commit a verified scalar state transition and return the typed reply.
 pub(crate) fn try_inline_scalar<R>(
  &self,contract:&ActorTypeContract,image:&CodeImage,
  evaluate:impl FnOnce(&mut [Value])->Option<R>,
 )->Option<R>{
  let mut guard=self.state.lock().unwrap_or_else(|error|error.into_inner());
  Self::check_guard(&guard,contract).ok()?;
  Self::check_image(&guard,image).ok()?;
  let revision=guard.revision.checked_add(1)?;
  let reply=match contract.state.len(){
   0=>evaluate(&mut []),
   1=>Self::inline_scalar_fields::<1,_>(&mut guard.state,contract,evaluate),
   2..=4=>Self::inline_scalar_fields::<4,_>(&mut guard.state,contract,evaluate),
   5..=MAX_INLINE_SCALAR_FIELDS=>Self::inline_scalar_fields::<MAX_INLINE_SCALAR_FIELDS,_>(&mut guard.state,contract,evaluate),
   _=>None,
  }?;
  guard.revision=revision;
  Some(reply)
 }
 /// Commit a verified batch of `delta` scalar state transitions.
 pub(crate) fn try_inline_scalar_batch<R>(
  &self,contract:&ActorTypeContract,image:&CodeImage,max_delta:u64,
  evaluate:impl FnOnce(&mut [Value])->Option<(u64,R)>,
 )->Option<R>{
  let mut guard=self.state.lock().unwrap_or_else(|error|error.into_inner());
  Self::check_guard(&guard,contract).ok()?;
  Self::check_image(&guard,image).ok()?;
  let _=guard.revision.checked_add(max_delta)?;
  let (delta,reply)=match contract.state.len(){
   0=>evaluate(&mut []),
   1=>Self::inline_scalar_fields::<1,_>(&mut guard.state,contract,evaluate),
   2..=4=>Self::inline_scalar_fields::<4,_>(&mut guard.state,contract,evaluate),
   5..=MAX_INLINE_SCALAR_FIELDS=>Self::inline_scalar_fields::<MAX_INLINE_SCALAR_FIELDS,_>(&mut guard.state,contract,evaluate),
   _=>None,
  }?;
  guard.revision=guard.revision.checked_add(delta)?;
  Some(reply)
 }
 fn inline_scalar_fields<const N:usize,R>(
  state:&mut Arc<WireValue>,contract:&ActorTypeContract,evaluate:impl FnOnce(&mut [Value])->Option<R>,
 )->Option<R>{
  use celc_mir::sum_layout::ValueShape;
  let WireValue::Record(fields)=state.as_ref() else{return None;};
  let mut values=[const{Value::Bool(false)};N];
  for (slot,field) in values.iter_mut().zip(&contract.state){
   *slot=match fields.get(&field.id)?{
    WireValue::U64(value)=>Value::U64(*value),
    WireValue::I64(value)=>Value::I64(*value),
    WireValue::Bool(value)=>Value::Bool(*value),
    _=>return None,
   };
  }
  let reply=evaluate(&mut values[..contract.state.len()])?;
  let mut encoded=[const{WireValue::Null};N];
  for ((slot,value),field) in encoded.iter_mut().zip(values).zip(&contract.state){
   *slot=match (&field.shape,value){
    (ValueShape::U64,Value::U64(n))=>WireValue::U64(n),
    (ValueShape::I64,Value::I64(n))=>WireValue::I64(n),
    (ValueShape::Bool,Value::Bool(flag))=>WireValue::Bool(flag),
    _=>return None,
   };
  }
  if let Some(WireValue::Record(fields))=Arc::get_mut(state){
   for (field,value) in contract.state.iter().zip(encoded){
    if let Some(slot)=fields.get_mut(&field.id){*slot=value;}else{fields.insert(field.id,value);}
   }
  }else{
   let mut fields=std::collections::BTreeMap::new();
   for (field,value) in contract.state.iter().zip(encoded){
    fields.insert(field.id,value);
   }
   *state=Arc::new(WireValue::Record(fields));
  }
  Some(reply)
 }
 pub(crate) fn commit_async(
  &self,contract:&ActorTypeContract,image:&CodeImage,handler:u32,
  revision:u64,original:Arc<WireValue>,completed:Completed,
 )->Result<WireValue,Fault>{
  let mut guard=self.state.lock().unwrap_or_else(|error|error.into_inner());
  Self::check_guard(&guard,contract)?;Self::check_image(&guard,image)?;
  if guard.revision!=revision||(!Arc::ptr_eq(&guard.state,&original)&&guard.state.as_ref()!=original.as_ref()){
   return Err(invalid("async Actor state/revision changed while waiting"));
  }
  let next_revision=revision.checked_add(1).ok_or_else(||invalid("async Actor revision exhausted"))?;
  let count=completed.state.len();
  if count==contract.state.len()&&count<=4&&contract.state.iter().all(|f|matches!(
   f.shape,celc_mir::sum_layout::ValueShape::I64|celc_mir::sum_layout::ValueShape::U64|celc_mir::sum_layout::ValueShape::Bool
  )){
   let signature=contract.handlers.iter().find(|h|h.id==handler).ok_or_else(||invalid("Handler removed"))?;
   let mut encoded=[const{(0u32,WireValue::Null)};4];
   for ((slot,value),field) in encoded.iter_mut().zip(&completed.state).zip(&contract.state){
    *slot=(field.id,encode_typed(&field.shape,value).map_err(|e|invalid(e.0))?);
   }
   let reply=match (&signature.output,completed.reply){
    (None,None)=>WireValue::Null,
    (Some(shape),Some(value))=>encode_typed(shape,&value).map_err(|e|invalid(e.0))?,
    _=>return Err(invalid("Actor reply signature mismatch")),
   };
   drop(original);
   if let WireValue::Record(fields)=Arc::make_mut(&mut guard.state){
    for (id,wire) in encoded.into_iter().take(count){
     fields.insert(id,wire);
    }
    guard.revision=next_revision;
    return Ok(reply);
   }
   return Err(invalid("async Actor state is not a record"));
  }
  let (next,reply)=finalize_value(contract,handler,&original,completed)?;
  guard.revision=next_revision;
  let old=std::mem::replace(&mut guard.state,Arc::new(next));drop(guard);drop(old);Ok(reply)
 }
 /// Commit Actor state and return the typed reply `Value` directly for local
 /// Actor-to-Actor calls, avoiding a wire encode/decode round-trip.
 pub(crate) fn commit_async_local(
  &self,contract:&ActorTypeContract,image:&CodeImage,handler:u32,
  revision:u64,original:Arc<WireValue>,completed:Completed,
 )->Result<Option<Value>,Fault>{
  let mut guard=self.state.lock().unwrap_or_else(|error|error.into_inner());
  Self::check_guard(&guard,contract)?;Self::check_image(&guard,image)?;
  if guard.revision!=revision||(!Arc::ptr_eq(&guard.state,&original)&&guard.state.as_ref()!=original.as_ref()){
   return Err(invalid("async Actor state/revision changed while waiting"));
  }
  let next_revision=revision.checked_add(1).ok_or_else(||invalid("async Actor revision exhausted"))?;
  let signature=contract.handlers.iter().find(|h|h.id==handler).ok_or_else(||invalid("Handler removed"))?;
  let reply=match (&signature.output,completed.reply){
   (None,None)=>None,
   (Some(shape),Some(value))=>{
    if celc_mir::owned_boundary::contains_carrier(shape){
     let wire=encode_typed(shape,&value).map_err(|e|invalid(e.0))?;
     Some(decode_typed(shape,&wire).map_err(|e|invalid(e.0))?)
    }else{
     crate::async_actor::validate_local_value(shape,&value)?;
     Some(value)
    }
   },
   _=>return Err(invalid("Actor reply signature mismatch")),
  };
  let count=completed.state.len();
  if count!=contract.state.len(){return Err(invalid("Actor state field count mismatch"));}
  if count<=4&&contract.state.iter().all(|f|matches!(
   f.shape,celc_mir::sum_layout::ValueShape::I64|celc_mir::sum_layout::ValueShape::U64|celc_mir::sum_layout::ValueShape::Bool
  )){
   let mut encoded=[const{(0u32,WireValue::Null)};4];
   for ((slot,value),field) in encoded.iter_mut().zip(&completed.state).zip(&contract.state){
    *slot=(field.id,encode_typed(&field.shape,value).map_err(|e|invalid(e.0))?);
   }
   drop(original);
   if let WireValue::Record(fields)=Arc::make_mut(&mut guard.state){
    for (id,wire) in encoded.into_iter().take(count){fields.insert(id,wire);}
    guard.revision=next_revision;
    return Ok(reply);
   }
   return Err(invalid("async Actor state is not a record"));
  }
  let mut fields=std::collections::BTreeMap::new();
  for (field,value) in contract.state.iter().zip(&completed.state){
   fields.insert(field.id,encode_typed(&field.shape,value).map_err(|e|invalid(e.0))?);
  }
  guard.revision=next_revision;
  let old=std::mem::replace(&mut guard.state,Arc::new(WireValue::Record(fields)));
  drop(guard);drop(old);
  Ok(reply)
 }
 pub fn new(plan:&ActorPlan,initial:&WireValue,revision:u64)
  ->Result<Self,Fault>{
  if revision==u64::MAX{
   return Err(Fault::InvalidPlan("Actor revision is exhausted".into()));
  }
  let initial=plan.contract.validate_state(initial)
   .map_err(|e|invalid(e.0))?;
  Ok(Self{state:Mutex::new(StoredActor{
   type_id:plan.contract.actor_type_id,
   schema_version:plan.contract.version,
   directory_hash:plan.contract.directory_hash,
   revision,state:Arc::new(initial),active_image:None,
  })})
 }
 /// Create an Actor bound to one already-authenticated CodeImage.
 /// Caller must verify release signatures before passing an image.
 pub fn new_pinned(
  plan:&ActorPlan,initial:&WireValue,revision:u64,
  image:Arc<CodeImage>
 )->Result<Self,Fault>{
  if image.state_schema!=plan.contract.version{
   return Err(Fault::InvalidPlan("Actor pinned image schema mismatch".into()));
  }
  let store=Self::new(plan,initial,revision)?;
  store.state.lock().unwrap_or_else(|p|p.into_inner())
   .active_image=Some(image);
  Ok(store)
 }
 fn check_guard(
  state:&StoredActor,contract:&ActorTypeContract
 )->Result<(),Fault>{
  if state.type_id!=contract.actor_type_id||
     state.schema_version!=contract.version||
     state.directory_hash!=contract.directory_hash{
   return Err(Fault::InvalidPlan("Actor contract differs from stored state".into()));
  }
  Ok(())
 }
 fn check_image(state:&StoredActor,code:&CodeImage)->Result<(),Fault>{
  if code.state_schema!=state.schema_version{
   return Err(Fault::InvalidPlan("Actor image schema version mismatch".into()));
  }
  if let Some(active)=&state.active_image{
   if active.version!=code.version||
      active.release_id!=code.release_id{
    return Err(Fault::InvalidPlan(
     "Actor invocation is pinned to a different CodeImage release".into()
    ));
   }
  }
  Ok(())
 }
 pub(crate) fn check_contract(
  &self,contract:&ActorTypeContract
 )->Result<(),Fault>{
  let lock=self.state.lock().unwrap_or_else(|p|p.into_inner());
  Self::check_guard(&lock,contract)
 }
 pub(crate) fn check_code(&self,code:&CodeImage)->Result<(),Fault>{
  let lock=self.state.lock().unwrap_or_else(|p|p.into_inner());
  Self::check_image(&lock,code)
 }
 pub fn snapshot(&self)->(u64,WireValue){
  let lock=self.state.lock().unwrap_or_else(|p|p.into_inner());
  (lock.revision,(*lock.state).clone())
 }
 pub(crate) fn try_snapshot_arc(&self)->Option<(u64,Arc<WireValue>)>{
  let lock=self.state.try_lock().ok()?;
  Some((lock.revision,Arc::clone(&lock.state)))
 }
 /// Get the state, revision and pinned CodeImage from ONE lock turn,
 /// for atomic state snapshot serialization during hot update.
 pub(crate) fn snapshot_release(
  &self,contract:&ActorTypeContract
 )->Result<(u64,Arc<WireValue>,Arc<CodeImage>),Fault>{
  let lock=self.state.lock().unwrap_or_else(|p|p.into_inner());
  Self::check_guard(&lock,contract)?;
  let image=lock.active_image.as_ref().ok_or_else(||
   Fault::InvalidPlan("Actor state snapshot requires a pinned CodeImage".into())
  )?;
  Self::check_image(&lock,image)?;
  Ok((lock.revision,Arc::clone(&lock.state),Arc::clone(image)))
 }
 pub fn start(
  &self,plan:&ActorPlan,code:Arc<CodeImage>,
  handler_id:u32,args:&[Value]
 )->Result<ActorInvocation,Fault>{
  let (revision,state)={
   let lock=self.state.lock().unwrap_or_else(|p|p.into_inner());
   Self::check_guard(&lock,&plan.contract)?;
   Self::check_image(&lock,&code)?;
   (lock.revision,Arc::clone(&lock.state))
  };
  plan.start(code,&state,revision,handler_id,args)
 }
 /// # Safety
 /// The native entrypoint must come from the same authenticated
 /// CodeImage as the provided and currently pinned release.
 pub unsafe fn start_native(
  &self,plan:&ActorPlan,code:Arc<CodeImage>,
  handler_id:u32,args:&[Value],entry:NativeEntrypoint
 )->Result<NativeActorInvocation,Fault>{
  let (revision,state)={
   let lock=self.state.lock().unwrap_or_else(|p|p.into_inner());
   Self::check_guard(&lock,&plan.contract)?;
   Self::check_image(&lock,&code)?;
   (lock.revision,Arc::clone(&lock.state))
  };
  unsafe{plan.start_native(code,&state,revision,handler_id,args,entry)}
 }
 /// Publish the next versioned state only if Handler code and input
 /// snapshot still match the current Actor release and revision.
 pub fn commit_native(
  &self,invocation:&NativeActorInvocation
 )->Result<Option<WireValue>,Fault>{
  let mut guard=self.state.lock().unwrap_or_else(|p|p.into_inner());
  Self::check_guard(&guard,&invocation.contract)?;
  Self::check_image(&guard,&invocation.code_image())?;
  let revision=guard.revision.checked_add(1)
   .ok_or_else(||Fault::InvalidPlan("Actor native revision overflow".into()))?;
  let Some((next,reply))=invocation.try_finish(
   &guard.state,guard.revision
  )? else{return Ok(None);};
  guard.revision=revision;
  let retired=std::mem::replace(&mut guard.state,Arc::new(next));
  drop(guard);
  drop(retired);
  Ok(Some(reply))
 }
 pub fn commit(
  &self,invocation:&ActorInvocation
 )->Result<Option<WireValue>,Fault>{
  let mut guard=self.state.lock().unwrap_or_else(|p|p.into_inner());
  Self::check_guard(&guard,&invocation.contract)?;
  Self::check_image(&guard,&invocation.code_image())?;
  let revision=guard.revision.checked_add(1)
   .ok_or_else(||Fault::InvalidPlan("Actor state revision overflow".into()))?;
  let Some((next,reply))=invocation.try_finish(
   &guard.state,guard.revision
  )? else{return Ok(None);};
  guard.revision=revision;
  let retired=std::mem::replace(&mut guard.state,Arc::new(next));
  drop(guard);
  drop(retired);
  Ok(Some(reply))
 }
 /// Hot-upgrade the Actor schema and canonical state in one short
 /// transaction. Existing state fields and Handler contracts must be
 /// additive-compatible. All old continuations remain bound to their
 /// original CodeImage and cannot overwrite the newer schema.
 ///
 /// The supplied new image must be authenticated by the caller's
 /// release loader; this method checks identity/contract consistency,
 /// not a cryptographic signature. Only forward CodeImage versions
 /// with distinct release IDs may replace an already pinned image.
 /// An active VM safepoint must be coordinated by the caller; this
 /// method provides the atomic Actor state/identity cutover only.
 /// Restore a previous MIR release after a failed *paused* group
 /// cutover. Only the exact migration revision and CodeImage may be
 /// reverted. Rollback increases the revision again, rather than
 /// reusing an already published revision (ABA defence).
 ///
 /// This is not an unrestricted downgrade entrypoint: the caller must
 /// own an unresumed ActorPause and retain the original snapshot.
 pub(crate) fn rollback_paused_upgrade(
  &self,old:&ActorPlan,new:&ActorPlan,
  expected_revision:u64,expected_image:&Arc<CodeImage>,
  original_revision:u64,original_state:&WireValue,
  original_image:Arc<CodeImage>,
 )->Result<u64,Fault>{
  let restored=old.contract.validate_state(original_state)
   .map_err(|e|invalid(e.0))?;
  let mut guard=self.state.lock().unwrap_or_else(|p|p.into_inner());
  Self::check_guard(&guard,&new.contract)?;
  if guard.revision!=expected_revision||
     original_revision.checked_add(1)!=Some(expected_revision)||
     !guard.active_image.as_ref().is_some_and(|image|
      Arc::ptr_eq(image,expected_image)){
   return Err(Fault::InvalidPlan(
    "Actor rollback rejected: state revision or CodeImage changed".into()
   ));
  }
  if original_image.state_schema!=old.contract.version{
   return Err(Fault::InvalidPlan(
    "Actor rollback original image schema mismatch".into()
   ));
  }
  let revision=guard.revision.checked_add(1)
   .ok_or_else(||Fault::InvalidPlan("Actor rollback revision exhausted".into()))?;
  guard.type_id=old.contract.actor_type_id;
  guard.schema_version=old.contract.version;
  guard.directory_hash=old.contract.directory_hash;
  guard.revision=revision;
  let retired=std::mem::replace(&mut guard.state,Arc::new(restored));
  let retired_image=guard.active_image.replace(original_image);
  drop(guard);
  drop(retired);
  drop(retired_image);
  Ok(revision)
 }
 pub fn upgrade_additive(
  &self,old:&ActorPlan,new:&ActorPlan,
  next_image:Arc<CodeImage>
 )->Result<(u64,WireValue),Fault>{
  self.upgrade_contracts(&old.contract,&new.contract,next_image)
 }
 pub(crate) fn upgrade_contracts(
  &self,old:&ActorTypeContract,new:&ActorTypeContract,next_image:Arc<CodeImage>
 )->Result<(u64,WireValue),Fault>{
  self.upgrade_with(old,new,next_image,|guard|
   old.migrate_state(new,&guard.state).map_err(|e|Fault::InvalidValue(e.0)))
 }
 pub(crate) fn upgrade_staged(
  &self,old:&ActorPlan,new:&ActorPlan,next_image:Arc<CodeImage>,snapshot:(u64,&Arc<CodeImage>),state:WireValue
 )->Result<(u64,WireValue),Fault>{
  self.upgrade_with(&old.contract,&new.contract,next_image,|guard|{
   if guard.revision!=snapshot.0||!guard.active_image.as_ref().is_some_and(|image|Arc::ptr_eq(image,snapshot.1)){
    return Err(invalid("Actor changed after state migration was staged"));
   }
   new.contract.validate_state(&state).map_err(|error|invalid(error.0))
  })
 }
 fn upgrade_with(
  &self,old:&ActorTypeContract,new:&ActorTypeContract,next_image:Arc<CodeImage>,
  convert:impl FnOnce(&StoredActor)->Result<WireValue,Fault>
 )->Result<(u64,WireValue),Fault>{
  if next_image.state_schema!=new.version{
   return Err(Fault::InvalidPlan("new Actor CodeImage schema mismatch".into()));
  }
  let mut guard=self.state.lock().unwrap_or_else(|p|p.into_inner());
  Self::check_guard(&guard,old)?;
  // A hot update is a forward-only transition between authenticated
  // release images. The old release must be pinned before cutover.
  // Reject rollback/same-version replacement without mutating state.
  let previous=guard.active_image.as_ref().ok_or_else(||
   Fault::InvalidPlan("Actor hot update requires an active CodeImage".into())
  )?;
  Self::check_image(&guard,previous)?;
  if next_image.version<=previous.version{
   return Err(Fault::InvalidPlan(
    "Actor hot update must increase CodeImage version".into()
   ));
  }
  if next_image.release_id==previous.release_id{
   return Err(Fault::InvalidPlan(
    "Actor hot update must use a distinct release identity".into()
   ));
  }
  let migrated=convert(&guard)?;
  // The paused group protocol must be able to reverse an upgrade
  // without reusing the old revision. Reserve the second increment
  // here too, so direct ActorStore callers cannot bypass preflight.
  if guard.revision>u64::MAX-2{
   return Err(Fault::InvalidPlan(
    "Actor upgrade requires revision headroom for rollback".into()
   ));
  }
  let revision=guard.revision.checked_add(1)
   .ok_or_else(||Fault::InvalidPlan("Actor revision exhausted on upgrade".into()))?;
  guard.schema_version=new.version;
  guard.directory_hash=new.directory_hash;
  guard.revision=revision;
  let retired_state=std::mem::replace(&mut guard.state,Arc::new(migrated.clone()));
  let retired_image=guard.active_image.replace(next_image);
  // CodeImage keepalive destruction can unload native code and invoke
  // nontrivial destructors. Never run that while holding Actor state.
  drop(guard);
  drop(retired_state);
  drop(retired_image);
  Ok((revision,migrated))
 }
}
pub struct ActorInvocation{
 pub(crate) task:Arc<Task>,
 pub(crate) contract:Arc<ActorTypeContract>,
 pub(crate) handler_id:u32,
 pub(crate) revision:u64,
 pub(crate) original:WireValue,
}
impl ActorInvocation{
 pub fn task(&self)->Arc<Task>{Arc::clone(&self.task)}
 pub fn enqueue(&self,scheduler:&SchedulerHandle)->bool{
  self.task.enqueue(scheduler)
 }
 pub fn run_slice(&self,budget:usize)->bool{self.task.run_slice(budget)}
 pub fn cancel(&self){self.task.cancel();}
 pub fn code_image(&self)->Arc<CodeImage>{self.task.code_image()}
 pub fn is_finished(&self)->bool{self.task.is_finished()}
 /// A single-consumer handoff of a terminal result. The Host MUST
 /// protect the read-revision/write-revision boundary with its Actor
 /// mailbox lock or atomic CAS. This check alone is not a distributed
 /// transaction and cannot protect against a concurrent VM commit
 /// between this call and its actual publication.
 pub fn try_finish(
  &self,current:&WireValue,current_revision:u64
 )->Result<Option<(WireValue,WireValue)>,Fault>{
  let Some(result)=self.task.take_result() else{return Ok(None);};
  let completed=match result{
   Poll::Yielded=>return Err(Fault::InvalidPlan("terminal queue yielded".into())),
   Poll::Failed(fault)=>return Err(fault),
   Poll::Complete(done)=>done,
  };
  if current_revision!=self.revision{
   return Err(Fault::InvalidPlan("Actor state revision changed while yielded".into()));
  }
  let current=self.contract.validate_state(current).map_err(|e|invalid(e.0))?;
  if current!=self.original{
   return Err(Fault::InvalidPlan("Actor state differs from invocation snapshot".into()));
  }
  finalize_value(&self.contract,self.handler_id,&self.original,completed)
   .map(Some)
 }
}

// One transaction builder shared by MIR interpreter and native LLVM
// continuation. Neither engine may publish a partial state or reply.
fn finalize_value(
 contract:&ActorTypeContract,handler_id:u32,original:&WireValue,
 completed:Completed
)->Result<(WireValue,WireValue),Fault>{
 let handler=contract.handlers.iter()
  .find(|h|h.id==handler_id)
  .ok_or_else(||invalid("Handler removed"))?;
 if completed.state.len()!=contract.state.len(){
  return Err(invalid("captured Actor state field count mismatch"));
 }
 // A small state patch needs no temporary heap-owned update list. Move every
 // value into staging; the contract still validates the whole transaction.
 let count=completed.state.len();
 let next=if count<=4{
  let mut updates=[const{(0,Value::Bool(false))};4];
  for ((slot,value),field) in updates.iter_mut().zip(completed.state).zip(&contract.state){*slot=(field.id,value);}
  contract.apply_state_patch(original,&updates[..count])
 }else{
  let updates=completed.state.into_iter().zip(&contract.state).map(|(value,field)|(field.id,value)).collect::<Vec<_>>();
  contract.apply_state_patch(original,&updates)
 }.map_err(|e|invalid(e.0))?;
 let reply=match (&handler.output,completed.reply){
  (None,None)=>WireValue::Null,
  (Some(shape),Some(value))=>encode_typed(shape,&value)
   .map_err(|e|invalid(e.0))?,
  _=>return Err(invalid("Actor reply signature mismatch")),
 };
 Ok((next,reply))
}
pub struct NativeActorInvocation{
 pub(crate) task:Arc<NativeTask>,
 pub(crate) contract:Arc<ActorTypeContract>,
 pub(crate) handler_id:u32,
 pub(crate) revision:u64,
 pub(crate) original:WireValue,
}
impl NativeActorInvocation{
 pub fn task(&self)->Arc<NativeTask>{Arc::clone(&self.task)}
 pub fn enqueue(&self,scheduler:&SchedulerHandle)->bool{
  self.task.enqueue(scheduler)
 }
 pub fn run_slice(&self,budget:usize)->bool{self.task.run_slice(budget)}
 pub fn cancel(&self){self.task.cancel();}
 pub fn code_image(&self)->Arc<CodeImage>{self.task.code_image()}
 pub fn is_finished(&self)->bool{self.task.is_finished()}
 /// Consume a native result once, with the same optimistic revision
 /// fence and exact recursive output contract as the MIR interpreter.
 pub fn try_finish(
  &self,current:&WireValue,current_revision:u64
 )->Result<Option<(WireValue,WireValue)>,Fault>{
  let Some(result)=self.task.take_result() else{return Ok(None);};
  let completed=match result{
   Poll::Yielded=>return Err(Fault::InvalidPlan("native terminal task yielded".into())),
   Poll::Failed(fault)=>return Err(fault),
   Poll::Complete(done)=>done,
  };
  if current_revision!=self.revision{
   return Err(Fault::InvalidPlan("Actor state changed during native yield".into()));
  }
  let normalized=self.contract.validate_state(current).map_err(|e|invalid(e.0))?;
  if normalized!=self.original{
   return Err(Fault::InvalidPlan("native Actor state snapshot is stale".into()));
  }
  finalize_value(&self.contract,self.handler_id,&self.original,completed)
   .map(Some)
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 fn plan()->ActorPlan{
  let source=r#"
   module game.resumable;
   actor Counter{
    state{
     count:u64=0
     latest:Option<Result<u64,bool>>=None()
    }
    on Advance(limit:u64)->Option<Result<u64,bool>>{
     while state.count<limit{
      state.count+=1,
      if state.count==2 -> begin continue; end end,
      state.latest=Some(Ok(state.count)),
      if state.count==6 -> begin break; end end
     }
     return state.latest;
    }
    on Reset(){
     state.count=0;
     state.latest=None();
     return;
    }
   }
  "#;
  ActorPlan::compile(&parse(source).unwrap(),"Counter",1).unwrap()
 }
 fn image()->Arc<CodeImage>{
  Arc::new(CodeImage::new(5,[5;32],1,()))
 }
 #[test]
 fn state_commit_staging_preserves_small_and_large_transactions(){
  for count in [0,1,4,5]{
   let fields=(1..=count).map(|id|format!("f{id}:u64=0")).collect::<Vec<_>>().join(" ");
   let source=format!("actor Sample {{ state {{ {fields} }} on Read()->u64{{return 1;}} }}");
   let plan=ActorPlan::compile(&parse(&source).unwrap(),"Sample",1).unwrap();let contract=plan.contract();
   let completed=Completed{reply:Some(Value::U64(7)),state:(1..=count).map(|id|Value::U64(id as u64)).collect()};
   let(next,reply)=finalize_value(contract,1,&contract.state_initial,completed).unwrap();assert_eq!(reply,WireValue::U64(7));
   for id in 1..=count{assert_eq!(contract.read_state_field(&next,id).unwrap(),Value::U64(id as u64));}
   assert!(finalize_value(contract,1,&contract.state_initial,Completed{reply:Some(Value::Bool(false)),state:(0..count).map(|_|Value::U64(0)).collect()}).is_err());
  }
 }
 static NATIVE_FRAME_SIZE:std::sync::atomic::AtomicUsize=
  std::sync::atomic::AtomicUsize::new(0);
 static NATIVE_STATE0:std::sync::atomic::AtomicUsize=
  std::sync::atomic::AtomicUsize::new(0);
 static NATIVE_STATE1:std::sync::atomic::AtomicUsize=
  std::sync::atomic::AtomicUsize::new(0);
 unsafe extern "C" fn native_reset_stub(
  frame:*mut u8,fuel:*mut u32
 )->i32{
  use std::sync::atomic::Ordering;
  let size=NATIVE_FRAME_SIZE.load(Ordering::Acquire);
  let output0=NATIVE_STATE0.load(Ordering::Acquire);
  let output1=NATIVE_STATE1.load(Ordering::Acquire);
  let bytes=unsafe{std::slice::from_raw_parts_mut(frame,size)};
  if unsafe{*fuel}==0{return 1;}
  unsafe{*fuel-=1;}
  let pc=u32::from_le_bytes(bytes[8..12].try_into().unwrap());
  if pc==1{
   bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
   bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
   1
  }else if pc==2{
   bytes[output0..output0+8].fill(0);
   bytes[output1..output1+24].fill(0);
   bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
   bytes[16..20].copy_from_slice(&2u32.to_le_bytes());
   0
  }else{3}
 }
 #[test]
 fn native_actor_resumption_uses_identical_revision_cas_and_type_validation(){
  use std::sync::atomic::Ordering;
  let plan=plan();
  let artifact=plan.native_machine(2).unwrap();
  assert!(artifact.step_count>0);
  assert_eq!(artifact.layout.output_state.len(),2);
  NATIVE_FRAME_SIZE.store(artifact.layout.size,Ordering::Release);
  NATIVE_STATE0.store(artifact.layout.output_state[0].offset,Ordering::Release);
  NATIVE_STATE1.store(artifact.layout.output_state[1].offset,Ordering::Release);
  let changed=plan.contract().apply_state_patch(
   &plan.contract().state_initial,
   &[
    (1,Value::U64(99)),
    (2,Value::Some(Box::new(Value::Ok(Box::new(Value::U64(99)))))),
   ]
  ).unwrap();
  let store=ActorStore::new(&plan,&changed,100).unwrap();
  // Safety: the local test entry uses the exact pointer/fuel signature
  // and the specific, validated native Handler frame layout.
  let old=unsafe{
   store.start_native(&plan,image(),2,&[],native_reset_stub)
  }.unwrap();
  let stale=unsafe{
   store.start_native(&plan,image(),2,&[],native_reset_stub)
  }.unwrap();
  assert!(old.run_slice(1));
  assert!(!old.run_slice(1));
  // The stub deliberately yields at pc=1 even with leftover fuel.
  assert!(stale.run_slice(2));
  assert!(!stale.run_slice(1));
  assert_eq!(store.commit_native(&old).unwrap(),Some(WireValue::Null));
  assert_eq!(store.snapshot().0,101);
  assert_eq!(plan.contract().read_state_field(&store.snapshot().1,1).unwrap(),
   Value::U64(0));
  assert_eq!(plan.contract().read_state_field(&store.snapshot().1,2).unwrap(),
   Value::None);
  assert!(matches!(store.commit_native(&stale),Err(Fault::InvalidPlan(_))));
 }
 fn complete(invocation:&ActorInvocation){
  let mut iterations=0;
  while invocation.run_slice(1){
   iterations+=1;
   assert!(iterations<50_000,"continuation failed to finish");
  }
 }
 #[test]
 fn actor_mir_yields_then_publishes_one_staged_state_and_reply(){
  let plan=plan();
  let prior=plan.contract().state_initial.clone();
  let run=plan.start(image(),&prior,20,1,&[Value::U64(9)]).unwrap();
  assert_eq!(run.code_image().version,5);
  assert_eq!(run.try_finish(&prior,20).unwrap(),None);
  complete(&run);
  let (updated,reply)=run.try_finish(&prior,20).unwrap().unwrap();
  assert_eq!(
   plan.contract().read_state_field(&updated,1).unwrap(),Value::U64(6)
  );
  let expected=Value::Some(Box::new(Value::Ok(Box::new(Value::U64(6)))));
  assert_eq!(plan.contract().read_state_field(&updated,2).unwrap(),expected);
  let output_shape=plan.contract().handlers[0].output.as_ref().unwrap();
  assert_eq!(decode_typed(output_shape,&reply).unwrap(),expected);
  assert_eq!(plan.contract().read_state_field(&prior,1).unwrap(),Value::U64(0));
  assert_eq!(run.try_finish(&prior,20).unwrap(),None);
 }
 #[test]
 fn actor_revision_fence_prevents_stale_continuation_commit(){
  let plan=plan();
  let original=plan.contract().state_initial.clone();
  let invocation=plan.start(image(),&original,8,1,&[Value::U64(7)]).unwrap();
  complete(&invocation);
  assert!(matches!(invocation.try_finish(&original,9),
   Err(Fault::InvalidPlan(_))
  ));
  assert_eq!(invocation.try_finish(&original,8).unwrap(),None);
  let changed=plan.contract().apply_state_patch(
   &original,&[(1,Value::U64(77))]
  ).unwrap();
  let other=plan.start(image(),&original,8,1,&[Value::U64(8)]).unwrap();
  complete(&other);
  assert!(matches!(other.try_finish(&changed,8),Err(Fault::InvalidPlan(_))));
 }
 #[test]
 fn actor_unit_reply_can_commit_state_change_without_fake_value(){
  let plan=plan();
  let prior=plan.contract().state_initial.clone();
  let invocation=plan.start(image(),&prior,3,2,&[]).unwrap();
  complete(&invocation);
  let (updated,reply)=invocation.try_finish(&prior,3).unwrap().unwrap();
  assert_eq!(reply,WireValue::Null);
  assert_eq!(
   plan.contract().read_state_field(&updated,2).unwrap(),Value::None
  );
 }
 #[test]
 fn wrong_code_version_and_recursive_argument_type_are_rejected(){
  let plan=plan();
  let initial=&plan.contract().state_initial;
  let mismatched=Arc::new(CodeImage::new(10,[10;32],2,()));
  assert!(matches!(
   plan.start(mismatched,initial,4,1,&[Value::U64(4)]),
   Err(Fault::InvalidPlan(_))
  ));
  assert!(matches!(
   plan.start(image(),initial,4,1,&[Value::I64(4)]),
   Err(Fault::InvalidValue(_))
  ));
  assert!(matches!(
   plan.start(image(),initial,4,99,&[]),Err(Fault::InvalidValue(_))
  ));
 }
 #[test]
 fn actor_store_uses_real_per_actor_revision_cas_for_two_concurrent_yields(){
  let plan=plan();
  let store=ActorStore::new(&plan,&plan.contract().state_initial,17).unwrap();
  let first=store.start(&plan,image(),1,&[Value::U64(8)]).unwrap();
  let second=store.start(&plan,image(),1,&[Value::U64(9)]).unwrap();
  // Neither invocation is published during execution. Both began at
  // revision 17, so only one may commit under the same Actor lock.
  complete(&first);complete(&second);
  assert!(store.commit(&first).unwrap().is_some());
  let (revision,next)=store.snapshot();
  assert_eq!(revision,18);
  assert_eq!(plan.contract().read_state_field(&next,1).unwrap(),Value::U64(6));
  assert!(matches!(store.commit(&second),Err(Fault::InvalidPlan(_))));
  assert_eq!(store.snapshot(),(revision,next));
  assert_eq!(store.commit(&first).unwrap(),None);
 }
 #[test]
 fn additive_hot_upgrade_is_atomic_and_invalidates_old_code_image_tasks(){
  let previous=r#"
   module app.upgrade;
   actor Counter{
    state{
     count:u64=0
    }
    on Put(next:u64)->u64{
     state.count=next;return state.count;
    }
   }
  "#;
  let newer=previous.replace(
   "count:u64=0",
   "count:u64=0 last:Option<Result<u64,bool>>=None()"
  );
  let old=ActorPlan::compile(&parse(previous).unwrap(),"Counter",1).unwrap();
  let next=ActorPlan::compile(&parse(&newer).unwrap(),"Counter",2).unwrap();
  let old_image=Arc::new(CodeImage::new(10,[10;32],1,()));
  let new_image=Arc::new(CodeImage::new(11,[11;32],2,()));
  let store=ActorStore::new_pinned(
   &old,&old.contract().state_initial,25,Arc::clone(&old_image)
  ).unwrap();
  let old_task=store.start(&old,Arc::clone(&old_image),1,&[Value::U64(9)])
   .unwrap();
  complete(&old_task);
  let (revision,migrated)=store.upgrade_additive(
   &old,&next,Arc::clone(&new_image)
  ).unwrap();
  assert_eq!(revision,26);
  assert_eq!(store.snapshot(),(revision,migrated.clone()));
  assert_eq!(next.contract().read_state_field(&migrated,1).unwrap(),
   Value::U64(0));
  assert_eq!(next.contract().read_state_field(&migrated,2).unwrap(),
   Value::None);
  assert!(matches!(store.commit(&old_task),Err(Fault::InvalidPlan(_))));
  assert!(store.start(&old,Arc::clone(&old_image),1,&[Value::U64(5)]).is_err());
  assert!(store.start(&next,Arc::clone(&old_image),1,&[Value::U64(5)]).is_err());
  let new_task=store.start(&next,new_image,1,&[Value::U64(17)]).unwrap();
  complete(&new_task);
  assert_eq!(store.commit(&new_task).unwrap(),Some(WireValue::U64(17)));
  assert_eq!(store.snapshot().0,27);
  assert_eq!(next.contract().read_state_field(&store.snapshot().1,1).unwrap(),
   Value::U64(17));
 }
 #[test]
 fn hot_update_rejects_rollback_duplicate_release_and_unpinned_actor(){
  let previous=r#"
   actor Counter{
    state{count:u64=0}
    on Put(next:u64)->u64{
     state.count=next;return state.count;
    }
   }
  "#;
  let next_source=previous.replace(
   "count:u64=0",
   "count:u64=0 total:u64=0"
  );
  let old=ActorPlan::compile(&parse(previous).unwrap(),"Counter",1).unwrap();
  let next=ActorPlan::compile(&parse(&next_source).unwrap(),"Counter",2).unwrap();
  let original=Arc::new(CodeImage::new(10,[10;32],1,()));
  let store=ActorStore::new_pinned(&old,&old.contract().state_initial,5,
   Arc::clone(&original)).unwrap();
  let before=store.snapshot();
  for invalid in [
   Arc::new(CodeImage::new(9,[11;32],2,())),
   Arc::new(CodeImage::new(10,[11;32],2,())),
   Arc::new(CodeImage::new(11,[10;32],2,())),
  ]{
   assert!(matches!(store.upgrade_additive(&old,&next,invalid),
    Err(Fault::InvalidPlan(_))));
   assert_eq!(store.snapshot(),before);
   assert_eq!(store.check_code(&original),Ok(()));
  }
  let unpinned=ActorStore::new(&old,&old.contract().state_initial,5).unwrap();
  assert!(matches!(unpinned.upgrade_additive(&old,&next,
   Arc::new(CodeImage::new(11,[11;32],2,()))),
   Err(Fault::InvalidPlan(_))));
  assert_eq!(unpinned.snapshot(),before);
  // A valid forward release still migrates after rejected attempts.
  assert!(store.upgrade_additive(&old,&next,
   Arc::new(CodeImage::new(11,[11;32],2,()))).is_ok());
  assert_eq!(store.snapshot().0,6);
 }

 #[test]
 fn actor_store_requires_two_revision_slots_before_forward_upgrade(){
  let previous=r#"
   actor Counter{
    state{count:u64=0}
    on Put(next:u64)->u64{
     state.count=next;return state.count;
    }
   }
  "#;
  let updated=previous.replace(
   "count:u64=0",
   "count:u64=0 total:u64=0"
  );
  let old=ActorPlan::compile(&parse(previous).unwrap(),"Counter",1).unwrap();
  let next=ActorPlan::compile(&parse(&updated).unwrap(),"Counter",2).unwrap();
  for revision in [u64::MAX-1,u64::MAX-2]{
   let pinned=Arc::new(CodeImage::new(10,[10;32],1,()));
   let store=ActorStore::new_pinned(
    &old,&old.contract().state_initial,revision,pinned
   ).unwrap();
   let target=Arc::new(CodeImage::new(11,[11;32],2,()));
   let result=store.upgrade_additive(&old,&next,Arc::clone(&target));
   if revision==u64::MAX-1{
    assert!(matches!(result,Err(Fault::InvalidPlan(_))));
    assert_eq!(store.snapshot().0,revision);
   }else{
    let (installed,_) = result.unwrap();
    assert_eq!(installed,u64::MAX-1);
    assert_eq!(store.rollback_paused_upgrade(
     &old,&next,installed,&target,revision,
     &old.contract().state_initial,
     Arc::new(CodeImage::new(10,[10;32],1,()))
    ).unwrap(),u64::MAX);
    assert_eq!(store.snapshot().0,u64::MAX);
    assert_eq!(store.snapshot().1,old.contract().state_initial);
   }
  }
 }

 #[test]
 fn competing_codeimage_upgrades_have_one_atomic_winner(){
  use std::sync::{Barrier,Arc};
  use std::thread;
  let base=r#"
   actor Counter{
    state{count:u64=0}
    on Put(next:u64)->u64{
     state.count=next;return state.count;
    }
   }
  "#;
  let expanded=base.replace(
   "count:u64=0",
   "count:u64=0 extra:u64=0"
  );
  let old=Arc::new(ActorPlan::compile(&parse(base).unwrap(),"Counter",1).unwrap());
  let new=Arc::new(ActorPlan::compile(
   &parse(&expanded).unwrap(),"Counter",2).unwrap());
  let pinned=Arc::new(CodeImage::new(7,[7;32],1,()));
  let store=Arc::new(ActorStore::new_pinned(
   &old,&old.contract().state_initial,12,pinned
  ).unwrap());
  let rendezvous=Arc::new(Barrier::new(3));
  let attempts:Vec<_>=(0..2u8).map(|index|{
   let old=Arc::clone(&old);
   let new=Arc::clone(&new);
   let store=Arc::clone(&store);
   let rendezvous=Arc::clone(&rendezvous);
   thread::spawn(move||{
    let release=Arc::new(CodeImage::new(
     8+index as u64,[8+index;32],2,()
    ));
    rendezvous.wait();
    let result=store.upgrade_additive(&old,&new,Arc::clone(&release));
    (release,result.is_ok())
   })
  }).collect();
  rendezvous.wait();
  let outcomes:Vec<_>=attempts.into_iter()
   .map(|worker|worker.join().unwrap()).collect();
  assert_eq!(outcomes.iter().filter(|(_,ok)|*ok).count(),1);
  let (revision,state)=store.snapshot();
  assert_eq!(revision,13);
  assert_eq!(new.contract().read_state_field(&state,1).unwrap(),
   Value::U64(0));
  assert_eq!(new.contract().read_state_field(&state,2).unwrap(),
   Value::U64(0));
  for (release,success) in outcomes{
   if success{assert_eq!(store.check_code(&release),Ok(()));}
   else{assert!(store.check_code(&release).is_err());}
  }
 }

 #[test]
 fn incompatible_hot_update_is_rejected_without_partial_schema_switch(){
  let source=r#"
   actor Store{
    state{current:u64=0}
    on Echo(v:u64)->u64{return v;}
   }
  "#;
  let incompatible=source.replace(
   "current:u64=0","current:bool=false"
  );
  let old=ActorPlan::compile(&parse(source).unwrap(),"Store",1).unwrap();
  let wrong=ActorPlan::compile(&parse(&incompatible).unwrap(),"Store",2).unwrap();
  let original_image=Arc::new(CodeImage::new(4,[4;32],1,()));
  let store=ActorStore::new_pinned(
   &old,&old.contract().state_initial,5,Arc::clone(&original_image)
  ).unwrap();
  let before=store.snapshot();
  assert!(store.upgrade_additive(
   &old,&wrong,Arc::new(CodeImage::new(5,[5;32],2,()))
  ).is_err());
  assert_eq!(store.snapshot(),before);
  let old_task=store.start(&old,original_image,1,&[Value::U64(10)]).unwrap();
  complete(&old_task);
  assert_eq!(store.commit(&old_task).unwrap(),Some(WireValue::U64(10)));
  assert_eq!(store.snapshot().0,6);
 }
 #[test]
 fn cancelled_actor_frame_never_produces_replacement_state(){
  let plan=plan();
  let initial=plan.contract().state_initial.clone();
  let invocation=plan.start(image(),&initial,1,1,&[Value::U64(50)]).unwrap();
  assert!(invocation.run_slice(2));
  invocation.cancel();
  assert!(!invocation.run_slice(1));
  assert_eq!(invocation.try_finish(&initial,1),Err(Fault::Cancelled));
  assert_eq!(
   plan.contract().read_state_field(&initial,1).unwrap(),
   Value::U64(0)
  );
 }
}
