//! Explicitly driven async Actor mailbox. A suspended Handler retains the
//! exclusive turn; subsequent messages stay in a bounded queue. No background
//! scheduler/effect thread, native image or network request is started here.
use std::collections::{BTreeMap,BTreeSet,VecDeque};
use std::sync::{Arc,Mutex,OnceLock};
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering};
use std::time::Instant;
use cel_code_lifetime::CodeImage;
use cel_schema::Value as WireValue;
use celc_actor::nested_contract::{ActorTypeContract,HandlerContract,decode_typed,encode_typed,encode_typed_with_digest,precompute_portable_digest};
use celc_async_mir::owned::{OwnedPlan,OwnedProgram};
use celc_mir::sum_layout::{Value,ValueShape};
use crate::{Completed,Fault,actor::ActorStore,owned_async};
use crate::vm_actor_bridge::VmActorCall;
pub use owned_async::{AwaitRequest,AwaitTicket};
#[path="actor_scalar_leaf.rs"]
mod local_leaf;
#[path="async_actor_upgrade.rs"]
mod upgrade;
pub use upgrade::{Upgrade,UpgradeStatus};
pub(crate) use upgrade::Replacement;
#[cfg(test)]
#[path="async_actor_upgrade_tests.rs"]
mod upgrade_tests;

fn contains_shared_shape(shape:&celc_mir::sum_layout::ValueShape)->bool{
 use celc_mir::sum_layout::ValueShape as S;
 match shape{
  S::Struct{name,fields}=>name.starts_with("__cel_shared_")||name.starts_with("__cel_local_ref___cel_shared_")||fields.iter().any(|(_,s)|contains_shared_shape(s)),
  S::Enum{name,variants}=>name.starts_with("__cel_shared_")||variants.iter().any(|(_,s)|s.as_ref().is_some_and(contains_shared_shape)),
  S::Array(s,_)|S::Slice(s)|S::Vector(s)|S::Map(s)|S::Option(s)=>contains_shared_shape(s),
  S::Result(a,b)=>contains_shared_shape(a)||contains_shared_shape(b),
  _=>false,
 }
}
// Compiler contracts are sorted by stable Handler ID. Dense IDs use a
// checked array index; sparse/versioned IDs use a logarithmic fallback.
// Never allocate an array sized by the maximum externally declared ID.
fn handler_index(handlers:&[HandlerContract],id:u32)->Option<usize>{
 if let Some(index)=id.checked_sub(1).map(|n|n as usize){
  if handlers.get(index).is_some_and(|h|h.id==id){return Some(index);}
 }
 handlers.binary_search_by_key(&id,|h|h.id).ok()
}
pub struct Plan{name:Arc<str>,contract:Arc<ActorTypeContract>,initial_state:Arc<WireValue>,handlers:BTreeMap<u32,Arc<owned_async::Executable>>,shell_entry:bool,uses_wait_any:bool,hot_state_eligible:bool,retain_scalar_state:bool,sync_local_handlers:BTreeSet<u32>,inline_host_handlers:BTreeSet<u32>,leaves:Box<[Option<local_leaf::Leaf>]>,send_leaves:Box<[Option<local_leaf::DirectSendLeaf>]>,pure_jit_eligible:Box<[bool]>,pure_jits:Box<[OnceLock<Option<owned_async::DirectPureJit>>]>,output_wire_digests:Box<[Option<[u8;16]>]>}
impl Plan{
 pub fn compile(program:&celc_parser::Program,name:&str,version:u32)->Result<Self,Fault>{
  Self::compile_external(program,name,version,&[])
 }
 pub(crate) fn compile_checked(program:&celc_parser::Program,name:&str,version:u32)->Result<Self,Fault>{
  Self::compile_with(program,name,version,Some(&[]),true)
 }
 /// Explicit host-effect names keep the previous intent-only semantics;
 /// every other declared async body runs as an internal async call.
 pub fn compile_external(program:&celc_parser::Program,name:&str,version:u32,external:&[&str])->Result<Self,Fault>{
  Self::compile_with(program,name,version,Some(external),false)
 }
 /// Compile a managed-only Actor that can call the local table service inside MIR.
 pub fn compile_managed(program:&celc_parser::Program,name:&str,version:u32)->Result<Self,Fault>{
  Self::compile_with(program,name,version,None,false)
 }
 pub(crate) fn compile_managed_checked(program:&celc_parser::Program,name:&str,version:u32)->Result<Self,Fault>{
  Self::compile_with(program,name,version,None,true)
 }
 fn compile_with(program:&celc_parser::Program,name:&str,version:u32,external:Option<&[&str]>,effects_checked:bool)->Result<Self,Fault>{
  if name.starts_with("__cel_shared_"){return Err(Fault::InvalidPlan(celc_async_mir::shared::DISABLED_MESSAGE.into()));}
  let (contract,handlers)=match (external,effects_checked){
   (Some(external),false)=>celc_actor::async_actor::lower_programs(program,name,version,external),
   (Some(external),true)=>celc_actor::async_actor::lower_programs_checked(program,name,version,external),
   (None,false)=>celc_actor::async_actor::lower_managed_programs(program,name,version),
   (None,true)=>celc_actor::async_actor::lower_managed_programs_checked(program,name,version),
  }.map_err(|error|Fault::InvalidPlan(error.0))?;
  if contract.state.iter().any(|f|contains_shared_shape(&f.shape))
   ||contract.handlers.iter().any(|h|h.arguments.iter().any(|a|contains_shared_shape(&a.shape))||h.output.as_ref().is_some_and(contains_shared_shape)){
   return Err(Fault::InvalidPlan(celc_async_mir::shared::DISABLED_MESSAGE.into()));
  }
  let initial_state=Arc::new(contract.validate_state(&contract.state_initial).map_err(|error|invalid(error.0))?);
  let one_shot=name=="__cel_dynamic_entry"||name==crate::scheduled_actor::SHELL_ENTRY_ACTOR;
  let handlers:BTreeMap<u32,Arc<owned_async::Executable>>=handlers.into_iter().map(|(id,plan)|{
   let prep=if one_shot{owned_async::Executable::prepare_one_shot(Arc::new(plan))}else{owned_async::Executable::prepare(Arc::new(plan))};
   prep.map(|executable|(id,executable)).map_err(|error|fault(&error))
  }).collect::<Result<_,_>>()?;
  let uses_wait_any=handlers.values().any(|exe|{
   exe.program().functions().values().any(|f|{
    f.segments().iter().any(|seg|matches!(&seg.exit,celc_async_mir::owned::SegmentExit::Await{callee,..} if callee.contains("wait_any")))
   })
  });
  // Eager request execution holds the caller's execution lock. Only a
  // verified local MIR leaf without generic calls may run there; helper,
  // NIF, host-effect and inline Actor calls retain normal queued execution.
  let sync_local_handlers:BTreeSet<u32>=handlers.iter().filter_map(|(id,exe)|{
   use celc_mir::nested::Op;
   (owned_async::Frame::is_single_segment_complete(exe)&&
    exe.program().entry().segments()[0].function.blocks.iter().all(|block|
     block.operations.iter().all(|op|!matches!(op,Op::Call{..}|Op::CallUnit{..}))))
    .then_some(*id)
  }).collect();
  let inline_host_handlers:BTreeSet<u32>=handlers.iter().filter_map(|(id,exe)|{
   use celc_mir::nested::Op;
   (sync_local_handlers.contains(id) || exe.is_inline_host_entry_eligible() || (owned_async::Frame::is_single_segment_complete(exe)&&
    exe.program().entry().segments()[0].function.blocks.iter().all(|block|
     block.operations.iter().all(|op|match op{
      Op::Call{name,..}|Op::CallUnit{name,..}=>celc_async_mir::owned::table_point_callee(name).is_some(),
      _=>true,
     }))))
    .then_some(*id)
  }).collect();
  let hot_state_eligible=contract.state.iter().all(|f|!celc_mir::owned_boundary::contains_carrier(&f.shape));
  let retain_scalar_state=contract.state.iter().all(|f|matches!(
   f.shape,celc_mir::sum_layout::ValueShape::I64|celc_mir::sum_layout::ValueShape::U64|celc_mir::sum_layout::ValueShape::Bool
  ));
  let leaves:Box<[Option<local_leaf::Leaf>]>=contract.handlers.iter().map(|h|handlers.get(&h.id).and_then(|exe|local_leaf::Leaf::prepare(exe,h,&contract))).collect();
  let send_leaves:Box<[Option<local_leaf::DirectSendLeaf>]>=contract.handlers.iter().enumerate().map(|(idx,h)|{
   if leaves[idx].is_some(){return None;}
   handlers.get(&h.id).and_then(|exe|local_leaf::DirectSendLeaf::prepare(exe,h,&contract))
  }).collect();
  let pure_jit_eligible:Box<[bool]>=contract.handlers.iter().enumerate().map(|(idx,h)|{
   leaves[idx].is_none()&&send_leaves[idx].is_none()
    &&handlers.get(&h.id).is_some_and(|exe|exe.is_direct_pure_acyclic_eligible())
  }).collect();
  let pure_jits:Box<[OnceLock<Option<owned_async::DirectPureJit>>]>=(0..contract.handlers.len()).map(|_|OnceLock::new()).collect();
  let output_wire_digests:Box<[Option<[u8;16]>]>=contract.handlers.iter().map(|h|h.output.as_ref().and_then(precompute_portable_digest)).collect();
  Ok(Self{name:name.into(),contract:Arc::new(contract),initial_state,handlers,shell_entry:name==crate::scheduled_actor::SHELL_ENTRY_ACTOR,uses_wait_any,hot_state_eligible,retain_scalar_state,sync_local_handlers,inline_host_handlers,leaves,send_leaves,pure_jit_eligible,pure_jits,output_wire_digests})
 }
 pub fn contract(&self)->&ActorTypeContract{&self.contract}
 #[inline]
 fn handler_index(&self,id:u32)->Option<usize>{handler_index(&self.contract.handlers,id)}
 #[inline]
 fn signature(&self,id:u32)->Option<&HandlerContract>{
  self.handler_index(id).map(|index|&self.contract.handlers[index])
 }
 #[inline]
 fn leaf(&self,id:u32)->Option<&local_leaf::Leaf>{
  self.handler_index(id).and_then(|index|self.leaves.get(index)?.as_ref())
 }
 #[inline]
 fn send_leaf(&self,id:u32)->Option<&local_leaf::DirectSendLeaf>{
  self.handler_index(id).and_then(|index|self.send_leaves.get(index)?.as_ref())
 }
 #[inline]
 fn pure_jit(&self,id:u32)->Option<&owned_async::DirectPureJit>{
  let index=self.handler_index(id)?;
  if !*self.pure_jit_eligible.get(index)?{return None;}
  self.pure_jits.get(index)?.get_or_init(||{
   let h=&self.contract.handlers[index];
   self.handlers.get(&h.id)?.direct_pure_acyclic_jit(h.arguments.len(),h.output.is_some())
  }).as_ref()
 }
 #[inline]
 fn output_wire_digest(&self,id:u32)->Option<&[u8;16]>{
  self.handler_index(id).and_then(|index|self.output_wire_digests.get(index)?.as_ref())
 }
 pub(crate) fn require_shell_compatible(&self,next:&Self)->Result<(),Fault>{
  if self.contract.directory_hash!=next.contract.directory_hash
   ||self.contract.state!=next.contract.state||self.contract.handlers!=next.contract.handlers{
   return Err(invalid("Shell reload changes an Actor contract; reset the session before changing its schema"));
  }
  Ok(())
 }
 pub fn handler_plan(&self,id:u32)->Option<&OwnedPlan>{self.handlers.get(&id).map(|program|program.program().entry())}
 pub fn handler_program(&self,id:u32)->Option<&OwnedProgram>{self.handlers.get(&id).map(|program|program.program())}
}
#[derive(Debug)]
pub enum Poll{Idle,Yielded,Awaiting(AwaitTicket),Finished{handler_id:u32,committed:bool,has_waiter:bool}}
#[derive(Debug)]
pub struct Rejected{pub fault:Fault,pub arguments:Vec<Value>}
#[derive(Clone,Debug,Default)]
pub struct CallReport{
 pub stats:crate::eval::Stats,pub output:Vec<u8>,
 #[cfg(feature="actor-profile")]
 pub timing:Option<Box<crate::perf::request::Timing>>,
}
/// Zero-allocation structural type validation for local Actor message values.
/// Replaces full wire encoding on local enqueue/reply paths when no `Owned<T>`
/// boundary carrier freezing is required.
pub(crate) fn validate_local_value(shape:&celc_mir::sum_layout::ValueShape,value:&Value)->Result<(),Fault>{
 shape.validate_verified_value(value).map_err(|e|invalid(e.0))
}
enum InvocationReport{Ready(CallReport),Shared(Arc<Mutex<CallReport>>)}
pub struct Invocation{pub receiver:crate::ReplySlot<Result<WireValue,Fault>>,report:InvocationReport}
impl Invocation{
 pub fn report(&self)->CallReport{
  match &self.report{
   InvocationReport::Ready(report)=>report.clone(),
   InvocationReport::Shared(report)=>crate::lock(report).clone(),
  }
 }
 pub(crate) fn completed(wire:WireValue,report:CallReport)->Self{
  Self{receiver:crate::ReplySlot::ready(Ok(wire)),report:InvocationReport::Ready(report)}
 }
 pub(crate) fn failed(fault:Fault,report:CallReport)->Self{
  Self{receiver:crate::ReplySlot::ready(Err(fault)),report:InvocationReport::Ready(report)}
 }
}
pub(crate) struct LocalInvocation{pub receiver:crate::ReplySlot<Result<Option<Value>,Fault>>,report:Arc<Mutex<CallReport>>}
impl LocalInvocation{pub fn report(&self)->CallReport{crate::lock(&self.report).clone()}}
// One atomic reservation covers both direct and ordinary admission. The
// existing nested-VM capacity includes an active turn; bytes only count
// queued arguments. Unbounded actors carry no quota allocation or RMW.
const DEFAULT_MAILBOX_BYTES:usize=64*1024*1024;
const MAILBOX_COUNT_SHIFT:u32=40;
const MAILBOX_BYTES_MASK:u64=(1u64<<MAILBOX_COUNT_SHIFT)-1;
const MAILBOX_MAX_PACKED_COUNT:u64=(1u64<<(64-MAILBOX_COUNT_SHIFT))-1;
pub(crate) struct MailboxQuota{capacity:usize,max_bytes:usize,used:AtomicU64}
pub(crate) struct MailboxReservation{quota:Arc<MailboxQuota>,bytes:usize}
impl MailboxQuota{
 fn new(capacity:usize)->Self{Self::with_max_bytes(capacity,DEFAULT_MAILBOX_BYTES)}
 fn with_max_bytes(capacity:usize,max_bytes:usize)->Self{
  Self{capacity,max_bytes:max_bytes.min(MAILBOX_BYTES_MASK as usize),used:AtomicU64::new(0)}
 }
 pub(crate) fn count(&self)->usize{(self.used.load(Ordering::Acquire)>>MAILBOX_COUNT_SHIFT) as usize}
 fn reserve(self:&Arc<Self>,bytes:usize)->Result<MailboxReservation,Fault>{
  if bytes>self.max_bytes{return Err(invalid("async Actor mailbox byte budget exceeded"));}
  let cap=(self.capacity as u64).min(MAILBOX_MAX_PACKED_COUNT);
  let max_bytes=self.max_bytes as u64;
  let add_bytes=bytes as u64;
  self.used.try_update(Ordering::AcqRel,Ordering::Acquire,|used|{
   let count=used>>MAILBOX_COUNT_SHIFT;
   let queued_bytes=used&MAILBOX_BYTES_MASK;
   if count>=cap{return None;}
   let next_bytes=queued_bytes.checked_add(add_bytes)?;
   if next_bytes>max_bytes{return None;}
   let next_count=count.checked_add(1)?;
   Some((next_count<<MAILBOX_COUNT_SHIFT)|next_bytes)
  }).map_err(|used|{
   let count=used>>MAILBOX_COUNT_SHIFT;
   if count>=cap{invalid("async Actor mailbox is full")}
   else{invalid("async Actor mailbox byte budget exceeded")}
  })?;
  Ok(MailboxReservation{quota:Arc::clone(self),bytes})
 }
 pub(crate) fn check_sync_admit(&self,values:&[Value])->Result<(),Fault>{
  let mut bytes=0usize;
  for value in values{
   bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?).ok_or_else(||invalid("mailbox size overflow"))?;
  }
  let current=self.used.load(Ordering::Acquire);
  let count=(current>>MAILBOX_COUNT_SHIFT) as usize;
  let used=(current&MAILBOX_BYTES_MASK) as usize;
  if count>=self.capacity||used.saturating_add(bytes)>self.max_bytes{
   return Err(invalid("Actor mailbox backpressure limit reached"));
  }
  Ok(())
 }
 pub(crate) fn reserve_values(self:&Arc<Self>,args:&[Value])->Result<MailboxReservation,Fault>{
  let mut bytes=0usize;
  for value in args{
   bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?).ok_or_else(||invalid("mailbox size overflow"))?;
  }
  self.reserve(bytes)
 }
}
impl MailboxReservation{
 fn start(&mut self){
  let bytes=std::mem::take(&mut self.bytes);
  if bytes>0{self.quota.used.fetch_sub(bytes as u64,Ordering::AcqRel);}
 }
}
impl Drop for MailboxReservation{
 fn drop(&mut self){
  let delta=(1u64<<MAILBOX_COUNT_SHIFT)+self.bytes as u64;
  self.quota.used.fetch_sub(delta,Ordering::AcqRel);
 }
}
pub(crate) struct Queued{call:VmActorCall,direct_args:Option<owned_async::DirectArgs>,bytes:usize,options:owned_async::Options,report:Option<Arc<Mutex<CallReport>>>,reservation:Option<MailboxReservation>}
impl Queued {
 pub(crate) fn reject(self,fault:Fault)->Rejected{Rejected{fault,arguments:self.call.arguments}}

 pub(crate) fn has_cancel_flag(&self,flag:&Arc<AtomicBool>)->bool{
  self.options.cancel.as_ref().is_some_and(|current|Arc::ptr_eq(current,flag))
 }
 pub(crate) fn cancelled(&self)->bool{
  self.options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire))
 }
}
struct Active{
 call:VmActorCall,frame:owned_async::Frame,revision:u64,original:Option<Arc<WireValue>>,failure:Option<Fault>,report:Option<Arc<Mutex<CallReport>>>,turn:Option<crate::service_events::Turn>,log_offset:usize,_reservation:Option<MailboxReservation>,
 #[cfg(feature="actor-profile")]
 timing:Option<Box<crate::perf::request::Timing>>,
}
/// Stack-lived reusable single-segment Frame for draining fire-and-forget
/// direct messages without per-message Frame/Machine/Active allocations.
pub(crate) struct FastBurst{
 handler_id:u32,
 frame:owned_async::Frame,
 custom_options:bool,
 arguments:usize,
 has_output:bool,
 reported_backend:bool,
 sync_local_ready:bool,
 sync_local_needs_host:bool,
 arg_shapes:Box<[celc_mir::sum_layout::ValueShape]>,
}
#[allow(clippy::large_enum_variant)]
pub(crate) enum SyncLocalOutcome{
 Completed(Result<Option<Value>,Fault>),
 Yielded{handler_id:u32,frame:owned_async::Frame,revision:u64,reservation:Option<MailboxReservation>},
 Fallback,
}
/// An embedding can poll this owner explicitly, or use scheduled_actor::Service
/// to arrange scheduler/timer wakeups. Waiting does not re-enter Actor state.
struct HotState{
 revision:u64,
 deferred_revisions:u64,
 original:Option<Arc<WireValue>>,
 values:Vec<Value>,
 native:Option<Box<crate::cranelift_jit::proc_stackless::NativeSlimState>>,
 values_stale:bool,
 previous:Option<Vec<Value>>,
 dirty:bool,
 state_modified:bool,
}
impl HotState{
 fn new(revision:u64,original:Arc<WireValue>,values:Vec<Value>,dirty:bool)->Self{
  Self{revision,deferred_revisions:0,original:Some(original),values,native:None,values_stale:false,previous:None,dirty,state_modified:dirty}
 }
 #[inline]
 fn materialize_values_if_stale(&mut self){
  if self.values_stale{
   if let Some(slim)=self.native.as_ref(){
    if let Some(decoded)=slim.decode_values(){
     self.values=decoded;
    }
   }
   self.values_stale=false;
  }
 }
 #[inline]
 fn sync_for_host_values(&mut self){
  self.materialize_values_if_stale();
  self.native=None;
 }
 #[inline]
 fn ensure_native_slim(&mut self,contract:&ActorTypeContract)->Option<&mut crate::cranelift_jit::proc_stackless::NativeSlimState>{
  if self.native.is_none(){
   let shapes:Vec<celc_mir::sum_layout::ValueShape>=contract.state.iter().map(|f|f.shape.clone()).collect();
   let slim=crate::cranelift_jit::proc_stackless::NativeSlimState::from_values(&shapes,&self.values)?;
   self.native=Some(Box::new(slim));
   self.values_stale=false;
  }
  self.native.as_deref_mut()
 }
 fn peek_values_cow(&self)->std::borrow::Cow<'_,[Value]>{
  if let Some(prev)=self.previous.as_ref(){
   return std::borrow::Cow::Borrowed(prev.as_slice());
  }
  if self.values_stale{
   if let Some(slim)=self.native.as_ref(){
    if let Some(decoded)=slim.decode_values(){
     return std::borrow::Cow::Owned(decoded);
    }
   }
  }
  std::borrow::Cow::Borrowed(self.values.as_slice())
 }
 fn update(&mut self,values:Vec<Value>){
  self.materialize_values_if_stale();
  self.native=None;
  if !self.state_modified&&self.values==values{
   self.dirty=true;
   return;
  }
  let previous=std::mem::replace(&mut self.values,values);
  // Preserve the last validated boundary until this slice's candidate is
  // checked. Moving the vector avoids cloning state fields or payloads.
  if self.deferred_revisions!=0&&!self.dirty{self.previous=Some(previous);}
  self.dirty=true;
  self.state_modified=true;
 }
}
pub struct Actor{
 events:Option<(u64,Arc<crate::service_events::Journal>)>,
 // Direct turns record statistics locally until the host reads the report.
 output_report:Option<crate::local_actor::Handle>,
 unreported_stats:Option<Box<crate::eval::Stats>>,
 plan:Arc<Plan>,image:Arc<CodeImage>,store:ActorStore,capacity:usize,mailbox_quota:Option<Arc<MailboxQuota>>,
 queue:VecDeque<Option<Queued>>,queue_head_seq:u64,live_queued:usize,cancel_index:Option<Box<CancelIndex>>,queued_bytes:usize,current:Option<Box<Active>>,closed:bool,
 options:Arc<owned_async::Options>,
 last_stats:crate::eval::Stats,
 admission_closed:bool,
 last_failure:Option<Box<Fault>>,
 last_options:Option<Box<owned_async::Options>>,
 queued_upgrade:Option<Box<upgrade::Queued>>,
 hot_state:Option<Box<HotState>>,
 spare_buffers:Option<Box<crate::RegisterBuffers>>,
 cached_burst:Option<Box<FastBurst>>,
}
#[derive(Default)]
struct CancelIndex{
 by_flag:std::collections::HashMap<usize,VecDeque<u64>>,
 by_budget:std::collections::HashMap<usize,VecDeque<u64>>,
}
impl CancelIndex{
 #[inline]
 fn remove_seq(map:&mut std::collections::HashMap<usize,VecDeque<u64>>,key:usize,seq:u64){
  if let Some(seqs)=map.get_mut(&key){
   if seqs.front()==Some(&seq){
    seqs.pop_front();
   }else if let Some(pos)=seqs.iter().position(|&x|x==seq){
    seqs.remove(pos);
   }
   if seqs.is_empty(){map.remove(&key);}
  }
 }
}
fn invalid(message:impl Into<String>)->Fault{Fault::InvalidValue(message.into())}
pub(crate) fn fault(error:&owned_async::Error)->Fault{
 match error{
  owned_async::Error::Cancelled=>Fault::Cancelled,owned_async::Error::DeadlineExceeded=>Fault::DeadlineExceeded,
  owned_async::Error::Machine(fault)=>fault.clone(),
  owned_async::Error::DepthExceeded=>Fault::DepthExceeded,
  owned_async::Error::MemoryExceeded=>Fault::MemoryExceeded,
  owned_async::Error::OutputExceeded=>Fault::OutputExceeded,
  other=>invalid(format!("async execution: {other:?}")),
 }
}
impl Actor{
 pub(crate) fn replace_shell_entry(&mut self,plan:Arc<Plan>,image:Arc<CodeImage>)->Result<(),Fault>{
  if !self.plan.shell_entry||!plan.shell_entry||self.pending()!=0||self.queued_upgrade.is_some()||self.admission_closed
   ||self.contract().actor_type_id!=plan.contract().actor_type_id
   ||!self.contract().state.is_empty()||!plan.contract().state.is_empty(){
   return Err(invalid("Shell entry replacement requires the same idle stateless Actor"));
  }
  let mut next=Self::new_shared(plan,image,self.capacity,Arc::clone(&self.options))?;
  next.events=self.events.clone();next.output_report=self.output_report.clone();
  next.mailbox_quota=self.mailbox_quota.clone();
  *self=next;Ok(())
 }
 pub fn new(plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,options:owned_async::Options)->Result<Self,Fault>{
  Self::new_shared(plan,image,capacity,Arc::new(options))
 }
 pub(crate) fn new_shared(plan:Arc<Plan>,image:Arc<CodeImage>,capacity:usize,options:Arc<owned_async::Options>)->Result<Self,Fault>{
  let store=ActorStore::new_async_shared(&plan.contract,Arc::clone(&image),Arc::clone(&plan.initial_state))?;
  Ok(Self{events:None,output_report:None,unreported_stats:None,plan,image,store,capacity,mailbox_quota:(capacity>0).then(||Arc::new(MailboxQuota::new(capacity))),queue:VecDeque::new(),queue_head_seq:0,live_queued:0,cancel_index:None,queued_bytes:0,current:None,closed:false,options,last_stats:Default::default(),admission_closed:false,last_failure:None,last_options:None,queued_upgrade:None,hot_state:None,spare_buffers:None,cached_burst:None})
 }
 /// Any Actor state without `Owned<T>` boundary carriers can stay in native
 /// `Value` form inside `hot_state` across a `drive_locked` burst, avoiding
 /// per-message `WireValue` encode/decode round-trips on `Struct`/`Vec`/`Map`/`String`.
 fn hot_state_eligible(&self)->bool{
  self.plan.hot_state_eligible
 }
 /// On-demand canonical state publication to `ActorStore` (`#24(ActorStore)`):
 /// materializes native `SlimActorHeap` slots into `ActorStore` only on snapshots,
 /// checkpoints, `code_change` / release upgrades, or actor close.
 #[inline]
 pub(crate) fn materialize_canonical_state_to_store(&mut self){self.finish_hot_state_inner(false,true,false);}
 /// Explicit publication barrier for snapshots, migrations and close.
 pub(crate) fn flush_hot_state(&mut self){self.materialize_canonical_state_to_store();}
 /// `ScheduledActor` hot-state retention across turns & idle transitions (`0` per-turn `value_wire`!).
 pub(crate) fn finish_scheduled_hot_state(&mut self,runnable:bool){self.finish_hot_state_inner(runnable,false,true);}
 /// Keep validated typed state through consecutive runnable slices (and clean
 /// read-only idle transitions) plus reusable burst frames until a publication barrier.
 #[allow(dead_code)]
 pub(crate) fn finish_hot_state(&mut self,runnable:bool){self.finish_hot_state_inner(runnable,false,false);}
 fn finish_hot_state_inner(&mut self,runnable:bool,barrier:bool,scheduled_persist:bool){
  let keep_caches=!barrier&&self.current.is_none()&&self.queued_upgrade.is_none()&&!self.closed&&!self.admission_closed;
  if !keep_caches{
   if let Some(buffers)=self.spare_buffers.take(){(*buffers).recycle();}
   self.cached_burst=None;
  }
  let Some(mut hot)=self.hot_state.take() else{return;};
  let clean_idle=!barrier&&!runnable&&!hot.dirty&&hot.deferred_revisions==0&&self.plan.hot_state_eligible&&keep_caches;
  if clean_idle{
   hot.previous=None;
   self.hot_state=Some(hot);
   return;
  }
  if !barrier&&!runnable&&!hot.state_modified&&self.plan.hot_state_eligible&&keep_caches{
   let revisions=hot.deferred_revisions+u64::from(hot.dirty);
   if revisions!=0{
    let original=hot.original.as_ref().expect("hot state original");
    match self.store.commit_async_revision_unchanged(&self.plan.contract,&self.image,hot.revision,revisions,original){
     Ok(next_revision)=>{
      hot.revision=next_revision;
      hot.deferred_revisions=0;
      hot.dirty=false;
      hot.previous=None;
      self.hot_state=Some(hot);
      return;
     }
     Err(error)=>{
      self.last_failure=Some(Box::new(error.clone()));
      if let Some(active)=self.current.as_mut().filter(|active|active.original.is_none()){
       active.failure=Some(error);
      }
      return;
     }
    }
   }
  }
  let retain=(runnable||scheduled_persist)&&self.plan.hot_state_eligible&&self.current.is_none()
   &&self.queued_upgrade.is_none()&&!self.closed&&!self.admission_closed;
  let valid_hot=!hot.dirty
   ||self.plan.retain_scalar_state
   ||(hot.native.is_some()&&hot.values_stale)
   ||self.plan.contract.state.iter().zip(&hot.values).all(|(field,value)|{
    if field.shape.contains_heap(){celc_mir::value_wire::validate_deferred_value(&field.shape,value).is_ok()}
    else{field.shape.validate_inline_wire_value(value).is_ok()}
   });
  if retain&&hot.revision.checked_add(hot.deferred_revisions).is_some_and(|revision|revision<u64::MAX-1)&&valid_hot{
   hot.deferred_revisions+=u64::from(hot.dirty);
   hot.dirty=false;
   hot.previous=None;
   self.hot_state=Some(hot);
   return;
  }
  hot.materialize_values_if_stale();
  let needs_original=self.current.as_ref().is_some_and(|active|active.original.is_none());
  let mut snapshot=hot.original.take().map(|original|(hot.revision,original));
  let revisions=hot.deferred_revisions+u64::from(hot.dirty);
  if revisions!=0{
   let (revision,original)=snapshot.take().expect("hot state original");
   let previous=hot.previous.take().map(|values|(Arc::clone(&original),values));
   if let Err(error)=self.store.commit_async_state_only(&self.plan.contract,&self.image,revision,revisions,original,&hot.values){
    if let Some((original,values))=previous{
     // An invalid latest candidate cannot discard previously validated turns.
     let _=self.store.commit_async_state_only(&self.plan.contract,&self.image,revision,hot.deferred_revisions,original,&values);
    }
    self.last_failure=Some(Box::new(error.clone()));
    if let Some(active)=self.current.as_mut().filter(|active|active.original.is_none()){
     active.failure=Some(error);
    }
    return;
   }
  }
  if needs_original{
   if snapshot.is_none(){
    match self.store.snapshot_release(&self.plan.contract){
     Ok((revision,original,_))=>snapshot=Some((revision,original)),
     Err(error)=>{
      self.last_failure=Some(Box::new(error.clone()));
      if let Some(active)=self.current.as_mut().filter(|active|active.original.is_none()){
       active.failure=Some(error);
      }
      return;
     }
    }
   }
   let (revision,original)=snapshot.expect("hot state committed snapshot");
   let active=self.current.as_mut().expect("active turn needs an original state");
   active.revision=revision;
   active.original=Some(original);
  }
 }
 pub(crate) fn track_events(&mut self,id:u64,journal:Arc<crate::service_events::Journal>){self.events=Some((id,journal));}
 pub(crate) fn track_output(&mut self,report:Option<crate::local_actor::Handle>){self.output_report=report;}
 #[inline]
 fn collect_unreported_output(&self,frame:&owned_async::Frame){
  // The frame already charged output quotas; empty turns need no report lock.
  if !frame.output().is_empty(){if let Some(report)=&self.output_report{report.collect_output(frame.output());}}
 }
 #[inline]
 fn record_unreported_stats(&mut self){
  if self.output_report.is_some(){self.unreported_stats.get_or_insert_default().merge(&self.last_stats);}
 }
 #[inline]
 fn record_fast_stats(&mut self,burst:&mut FastBurst){
  // A completed reusable frame keeps the same backend for the whole burst.
  // Account the labels once, and the actual resource usage on every turn.
  if burst.reported_backend{
   if let Some(total)=&mut self.unreported_stats{total.merge_usage(&self.last_stats);return;}
  }
  self.record_unreported_stats();
  burst.reported_backend=true;
 }
 pub(crate) fn flush_unreported_stats(&mut self){
  if let (Some(report),Some(stats))=(&self.output_report,self.unreported_stats.take()){
   report.collect_stats(*stats);
  }
 }
 fn event_turn(&self,frame:&owned_async::Frame,handler:u32)->Option<crate::service_events::Turn>{
  let(id,journal)=self.events.as_ref()?;if !journal.enabled(){return None;}
  let(version,schema,release)=frame.event_version();
  Some(crate::service_events::Turn{actor_id:*id,actor_type:self.plan.contract.actor_type_id,handler_id:handler,handler:crate::service_events::clipped(&self.plan.signature(handler)?.name,512),invocation:frame.turn_id(),version,schema,release,native:frame.is_native()})
 }
 fn flush_logs(&self,active:&mut Active){
  let(Some((_,journal)),Some(turn))=(&self.events,&mut active.turn)else{return;};if !journal.enabled(){return;}
  (turn.version,turn.schema,turn.release)=active.frame.event_version();turn.native=active.frame.is_native();
  let output=active.frame.output();
  while active.log_offset<output.len(){
   let mut end=(active.log_offset+crate::service_events::LOG_CHUNK).min(output.len());
   // print emits UTF-8. Split large output without splitting a code point.
   while end<output.len()&&(output[end]&0xc0)==0x80{end-=1;}
   let text=String::from_utf8_lossy(&output[active.log_offset..end]).into_owned();
   journal.publish(turn.clone(),crate::service_events::Kind::Log{offset:active.log_offset,text});active.log_offset=end;
  }
 }
 fn publish_failure(&self,active:&Active,error:&Fault,phase:&'static str){
  let(Some((_,journal)),Some(turn))=(&self.events,&active.turn)else{return;};if !journal.enabled(){return;}
  let mut turn=turn.clone();(turn.version,turn.schema,turn.release)=active.frame.event_version();turn.native=active.frame.is_native();
  journal.publish(turn,crate::service_events::Kind::Failure{error:crate::service_events::clipped(&format!("{error:?}"),4096),phase,stack:active.frame.diagnostic_stack()});
 }
 pub(crate) fn contract(&self)->&ActorTypeContract{self.plan.contract()}
 pub(crate) fn check_shell_plan(&self,next:&Plan,image:&CodeImage)->Result<(),Fault>{
  if self.queued_upgrade.is_some(){return Err(invalid("an Actor upgrade is already pending"));}
  self.plan.require_shell_compatible(next)?;
  self.store.check_contract(next.contract())?;
  self.store.check_code(image)
 }
 pub(crate) fn install_shell_plan(&mut self,next:Arc<Plan>){
  // A running Frame retains its executable. Its commit uses the same
  // contract and CodeImage, and the next turn selects the new Handler code.
  self.cached_burst=None;
  self.plan=next;
 }
 pub fn snapshot(&self)->(u64,WireValue){
  if let Some(hot)=self.hot_state.as_ref().filter(|hot|hot.deferred_revisions!=0||hot.dirty){
   let values=hot.peek_values_cow();
   let revision=hot.revision+hot.deferred_revisions+u64::from(hot.dirty&&hot.previous.is_none());
   if let Ok(fields)=self.plan.contract.state.iter().zip(values.iter()).map(|(field,value)|{
    encode_typed(&field.shape,value).map(|value|(field.id,value))
   }).collect::<Result<_,_>>(){return (revision,WireValue::Record(fields));}
  }
  self.store.snapshot()
 }

 fn validate_scalar_hot_values(&self,values:&[Value])->Result<(),Fault>{
  if self.plan.retain_scalar_state&&!self.plan.contract.state.iter().zip(values).all(|(field,value)|matches!(
   (&field.shape,value),(ValueShape::I64,Value::I64(_))|(ValueShape::U64,Value::U64(_))|(ValueShape::Bool,Value::Bool(_))
  )){return Err(invalid("Actor scalar state has incompatible type"));}
  Ok(())
 }
 fn update_hot_values(&mut self,values:Vec<Value>)->Result<(),Fault>{
  self.validate_scalar_hot_values(&values)?;
  self.hot_state.as_mut().unwrap().update(values);
  Ok(())
 }
 pub fn code_image(&self)->Arc<CodeImage>{Arc::clone(&self.image)}
 pub(crate) fn observer_name(&self)->Arc<str>{self.plan.name.clone()}
 pub(crate) fn observer_mailbox(&self)->(usize,usize){(self.capacity,self.queued_bytes)}
 pub(crate) fn observer_queue_named(&self,limit:usize)->Vec<(u32,Option<String>,usize)>{
  self.queue.iter().flatten().take(limit).map(|q|(
   q.call.handler_id,
   self.plan.signature(q.call.handler_id).map(|h|h.name.clone()),
   q.bytes,
  )).collect()
 }
 pub(crate) fn observer_state_preview(&self,limit:usize)->Vec<(String,String)>{
  fn trunc(s:String)->String{
   if s.chars().count()>96{
    let mut out:String=s.chars().take(95).collect();
    out.push('…');
    return out;
   }
   s
  }
  fn fmt_wire(v:&WireValue,depth:u8)->String{
   match v{
    WireValue::Null=>"null".into(),
    WireValue::Bool(b)=>b.to_string(),
    WireValue::I64(n)=>n.to_string(),
    WireValue::U64(n)=>n.to_string(),
    WireValue::Text(t)=>trunc(format!("{t:?}")),
    WireValue::Bytes(b)=>{
     let mut out=format!("<<{} B:",b.len());
     for byte in b.iter().take(12){use std::fmt::Write; let _=write!(out," {byte:02x}");}
     if b.len()>12{out.push_str(" …");}
     out.push_str(">>");
     out
    }
    WireValue::Array(items)=>{
     if depth>=2{return format!("[{} items]",items.len());}
     let mut parts:Vec<String>=items.iter().take(6).map(|x|fmt_wire(x,depth+1)).collect();
     if items.len()>6{parts.push(format!("…+{}",items.len()-6));}
     trunc(format!("[{}]",parts.join(", ")))
    }
    WireValue::Record(fields)=>{
     if depth>=2{return format!("{{{} fields}}",fields.len());}
     let mut parts:Vec<String>=fields.iter().take(6).map(|(k,x)|format!("#{k}: {}",fmt_wire(x,depth+1))).collect();
     if fields.len()>6{parts.push(format!("…+{}",fields.len()-6));}
     trunc(format!("{{{}}}",parts.join(", ")))
    }
   }
  }
  fn fmt_val(v:&Value,depth:u8)->String{
   match v{
    Value::I64(n)=>n.to_string(),
    Value::U64(n)=>n.to_string(),
    Value::Bool(b)=>b.to_string(),
    Value::Char(c)=>format!("{c:?}"),
    Value::Float(f)=>format!("{f:?}"),
    Value::Wide(w)=>format!("{w:?}"),
    Value::Text(t)=>trunc(format!("{t:?}")),
    Value::Atom(a)=>format!("'{}'",a.as_str()),
    Value::Bytes(b)=>{
     let sl=b.as_slice();
     let mut out=format!("<<{} B:",sl.len());
     for byte in sl.iter().take(12){use std::fmt::Write; let _=write!(out," {byte:02x}");}
     if sl.len()>12{out.push_str(" …");}
     out.push_str(">>");
     out
    }
    Value::Array(items)|Value::Slice(items)=>{
     if depth>=2{return format!("[{} items]",items.len());}
     let mut parts:Vec<String>=items.iter().take(6).map(|x|fmt_val(x,depth+1)).collect();
     if items.len()>6{parts.push(format!("…+{}",items.len()-6));}
     trunc(format!("[{}]",parts.join(", ")))
    }
    Value::Vector{elements,..}=>{
     let sl=elements.as_slice();
     if depth>=2{return format!("Vec({} items)",sl.len());}
     let mut parts:Vec<String>=sl.iter().take(6).map(|x|fmt_val(x,depth+1)).collect();
     if sl.len()>6{parts.push(format!("…+{}",sl.len()-6));}
     trunc(format!("[{}]",parts.join(", ")))
    }
    Value::Map(m)=>format!("Map({} entries)",m.len()),
    Value::None=>"None".into(),
    Value::Some(inner)=>trunc(format!("Some({})",fmt_val(inner,depth+1))),
    Value::Ok(inner)=>trunc(format!("Ok({})",fmt_val(inner,depth+1))),
    Value::Err(inner)=>trunc(format!("Err({})",fmt_val(inner,depth+1))),
    Value::Record(items)=>{
     if depth>=2{return format!("Record({} fields)",items.len());}
     let mut parts:Vec<String>=items.iter().take(6).map(|x|fmt_val(x,depth+1)).collect();
     if items.len()>6{parts.push(format!("…+{}",items.len()-6));}
     trunc(format!("{{{}}}",parts.join(", ")))
    }
    Value::Variant{tag,payload}=>match payload{
     Some(inner)=>trunc(format!("Variant#{tag}({})",fmt_val(inner,depth+1))),
     None=>format!("Variant#{tag}"),
    },
    Value::Owned(_)=>"<handle>".into(),
   }
  }
  let state_fields=&self.plan.contract.state;
  if let Some(hot)=self.hot_state.as_ref(){
   let values=hot.peek_values_cow();
   return state_fields.iter().zip(values.iter()).take(limit)
    .map(|(f,v)|(f.name.clone(),fmt_val(v,0))).collect();
  }
  if let Some((_,arc))=self.store.try_snapshot_arc(){
   if let WireValue::Record(map)=arc.as_ref(){
    return state_fields.iter().take(limit).map(|f|{
     let val=match map.get(&f.id){
      Some(v@WireValue::Bytes(b)) if b.len()<=4096=>{
       match decode_typed(&f.shape,v){
        Ok(decoded)=>fmt_val(&decoded,0),
        Err(_)=>fmt_wire(v,0),
       }
      }
      Some(v)=>fmt_wire(v,0),
      None=>"—".into(),
     };
     (f.name.clone(),val)
    }).collect();
   }
  }
  state_fields.iter().take(limit).map(|f|(f.name.clone(),"(busy)".into())).collect()
 }
 pub fn pending(&self)->usize{self.live_queued+usize::from(self.current.is_some())}
 fn push_queued(&mut self,queued:Queued){
  let seq=self.queue_head_seq.wrapping_add(self.queue.len() as u64);
  let flag_key=queued.options.cancel.as_ref().map(|f|Arc::as_ptr(f) as usize);
  let budget_key=queued.options.shared.as_ref().map(|b|Arc::as_ptr(b) as usize);
  if flag_key.is_some()||budget_key.is_some(){
   let idx=self.cancel_index.get_or_insert_with(||Box::new(CancelIndex::default()));
   if let Some(k)=flag_key{idx.by_flag.entry(k).or_default().push_back(seq);}
   if let Some(k)=budget_key{idx.by_budget.entry(k).or_default().push_back(seq);}
  }
  self.queued_bytes+=queued.bytes;
  self.live_queued+=1;
  if self.queue.capacity()==0{self.queue.reserve_exact(1);}
  self.queue.push_back(Some(queued));
 }
 fn unindex_queued(&mut self,queued:&Queued,seq:u64){
  if let Some(idx)=self.cancel_index.as_mut(){
   if let Some(f)=queued.options.cancel.as_ref(){
    CancelIndex::remove_seq(&mut idx.by_flag,Arc::as_ptr(f) as usize,seq);
   }
   if let Some(b)=queued.options.shared.as_ref(){
    CancelIndex::remove_seq(&mut idx.by_budget,Arc::as_ptr(b) as usize,seq);
   }
  }
 }
 fn trim_queue_front(&mut self){
  while matches!(self.queue.front(),Some(None)){
   self.queue.pop_front();
   self.queue_head_seq=self.queue_head_seq.wrapping_add(1);
  }
  if self.live_queued==0{
   self.queue.clear();
   if let Some(idx)=self.cancel_index.as_mut(){
    idx.by_flag.clear();
    idx.by_budget.clear();
   }
  }
  if self.queue.capacity()>64&&self.queue.len().saturating_mul(4)<=self.queue.capacity(){
   self.queue.shrink_to(self.queue.len().max(16));
  }
 }
 fn pop_queued(&mut self)->Option<Queued>{
  while let Some(slot)=self.queue.pop_front(){
   let seq=self.queue_head_seq;
   self.queue_head_seq=self.queue_head_seq.wrapping_add(1);
   if let Some(queued)=slot{
    self.live_queued-=1;
    self.queued_bytes-=queued.bytes;
    if self.live_queued==0{
     self.queue.clear();
     if let Some(idx)=self.cancel_index.as_mut(){
      idx.by_flag.clear();
      idx.by_budget.clear();
     }
     if self.queue.capacity()>64{self.queue.shrink_to(16);}
    }else{
     self.unindex_queued(&queued,seq);
    }
    return Some(queued);
   }
  }
  None
 }
 fn clear_queue(&mut self){
  self.queue.clear();
  self.live_queued=0;
  self.queued_bytes=0;
  self.cancel_index=None;
  if self.queue.capacity()>64{self.queue.shrink_to(16);}
 }
 pub(crate) fn release_idle_caches(&mut self){
  if let Some(buffers)=self.spare_buffers.take(){(*buffers).recycle();}
  self.cached_burst=None;
  if self.live_queued==0{
   self.queue.clear();
   if self.queue.capacity()>16{self.queue.shrink_to_fit();}
   self.cancel_index=None;
  }
 }
 pub(crate) fn mailbox_quota(&self)->Option<Arc<MailboxQuota>>{self.mailbox_quota.clone()}
 pub(crate) fn attach_active_mailbox(&mut self,mut reservation:Option<MailboxReservation>){
  if let Some(slot)=reservation.as_mut(){slot.start();}
  self.current.as_mut().expect("active direct turn")._reservation=reservation;
 }
 pub(crate) fn at_handler_boundary(&self)->bool{self.current.is_none()}
 pub fn statistics(&self)->crate::eval::Stats{self.current.as_ref().map_or(self.last_stats,|active|active.frame.statistics())}
 pub(crate) fn current_turn_id(&self)->Option<u64>{self.current.as_ref().map(|active|active.turn.as_ref().map_or_else(||active.frame.turn_id(),|turn|turn.invocation))}
 pub(crate) fn diagnostic_stack(&self,include_stack:bool)->(Option<String>,Vec<owned_async::FrameLocation>){
  self.current.as_ref().map_or((None,vec![]),|active|(
   self.plan.signature(active.call.handler_id).map(|handler|handler.name.clone()),
   if include_stack{active.frame.diagnostic_stack()}else{Vec::new()}))
 }
 pub(crate) fn current_deadline(&self)->Option<Instant>{self.current.as_ref().and_then(|active|active.frame.deadline())}
 pub(crate) fn current_options(&self)->Option<owned_async::Options>{self.current.as_ref().map(|active|active.frame.execution_options())}
 pub(crate) fn current_lifetime(&self)->Option<std::sync::Weak<AtomicBool>>{self.current.as_ref().map(|active|active.frame.task_lifetime())}
 pub(crate) fn take_failure(&mut self)->Option<Fault>{self.last_failure.take().map(|f|*f)}
 pub(crate) fn last_options(&self)->Option<owned_async::Options>{self.last_options.as_deref().cloned()}
 fn remember_options(&mut self,options:&owned_async::Options){
  if let Some(last)=self.last_options.as_deref_mut(){last.clone_from(options);}
  else{self.last_options=Some(Box::new(options.clone()));}
 }
 pub(crate) fn seal(&mut self){self.admission_closed=true;self.discard_pending_upgrade();self.clear_queue();}
 pub(crate) fn cancel_budget(&mut self,budget:&Arc<owned_async::SharedBudget>)->bool{
  let key=Arc::as_ptr(budget) as usize;
  if let Some(seqs)=self.cancel_index.as_mut().and_then(|idx|idx.by_budget.remove(&key)){
   for seq in seqs{
    let off=seq.wrapping_sub(self.queue_head_seq) as usize;
    if let Some(slot)=self.queue.get_mut(off){
     if slot.as_ref().is_some_and(|q|q.options.shared.as_ref().is_some_and(|c|Arc::ptr_eq(c,budget))){
      let queued=slot.take().unwrap();
      self.live_queued-=1;
      self.queued_bytes-=queued.bytes;
      if let Some(f)=queued.options.cancel.as_ref(){
       if let Some(idx)=self.cancel_index.as_mut(){
        CancelIndex::remove_seq(&mut idx.by_flag,Arc::as_ptr(f) as usize,seq);
       }
      }
      let _=queued.call.reply.send(Err(Fault::Cancelled));
     }
    }
   }
   self.trim_queue_front();
  }
  if self.current.as_ref().is_some_and(|active|active.frame.uses_budget(budget)){self.cancel_current()}else{false}
 }
 // Only called when a target received a direct cancellation signal (or
 // admission needs to reclaim cancelled mailbox entries). No scans on the
 // ordinary request path. Keep FIFO order and release each reservation.
 fn purge_cancelled_queued(&mut self){
  if self.live_queued==0{return;}
  let head=self.queue_head_seq;
  for (off,slot) in self.queue.iter_mut().enumerate(){
   if slot.as_ref().is_some_and(|q|q.options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire))){
    let queued=slot.take().unwrap();
    self.live_queued-=1;
    self.queued_bytes-=queued.bytes;
    let seq=head.wrapping_add(off as u64);
    if let Some(idx)=self.cancel_index.as_mut(){
     if let Some(f)=queued.options.cancel.as_ref(){
      CancelIndex::remove_seq(&mut idx.by_flag,Arc::as_ptr(f) as usize,seq);
     }
     if let Some(b)=queued.options.shared.as_ref(){
      CancelIndex::remove_seq(&mut idx.by_budget,Arc::as_ptr(b) as usize,seq);
     }
    }
    queued.call.reply.send_error(Fault::Cancelled);
   }
  }
  self.trim_queue_front();
 }
 pub(crate) fn cancel_marked_requests(&mut self)->bool{
  self.purge_cancelled_queued();
  if self.current.as_ref().is_some_and(|active|active.frame.execution_options().cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire))){
   self.cancel_current()
  }else{false}
 }
 pub(crate) fn cancel_flag(&mut self,flag:&Arc<AtomicBool>)->bool{
  let key=Arc::as_ptr(flag) as usize;
  if let Some(seqs)=self.cancel_index.as_mut().and_then(|idx|idx.by_flag.remove(&key)){
   for seq in seqs{
    let off=seq.wrapping_sub(self.queue_head_seq) as usize;
    if let Some(slot)=self.queue.get_mut(off){
     if slot.as_ref().is_some_and(|q|q.options.cancel.as_ref().is_some_and(|c|Arc::ptr_eq(c,flag))){
      let queued=slot.take().unwrap();
      self.live_queued-=1;
      self.queued_bytes-=queued.bytes;
      if let Some(b)=queued.options.shared.as_ref(){
       if let Some(idx)=self.cancel_index.as_mut(){
        CancelIndex::remove_seq(&mut idx.by_budget,Arc::as_ptr(b) as usize,seq);
       }
      }
      let _=queued.call.reply.send(Err(Fault::Cancelled));
     }
    }
   }
   self.trim_queue_front();
  }
  if self.current.as_ref().is_some_and(|active|active.frame.uses_cancel_flag(flag)){
   self.cancel_current()
  }else{false}
 }
 pub fn try_call(&mut self,handler:u32,arguments:Vec<Value>)->Result<crate::ReplySlot<Result<WireValue,Fault>>,Rejected>{
  self.try_call_with_options(handler,arguments,self.options.as_ref().clone())
 }
 pub fn try_call_with_options(&mut self,handler:u32,arguments:Vec<Value>,options:owned_async::Options)->Result<crate::ReplySlot<Result<WireValue,Fault>>,Rejected>{
  self.try_call_reported(handler,arguments,options).map(|invocation|invocation.receiver)
 }
 pub fn try_call_reported(&mut self,handler:u32,arguments:Vec<Value>,options:owned_async::Options)->Result<Invocation,Rejected>{
  let (invocation,queued)=self.prepare_reported(handler,arguments,options)?;
  self.queue_reported(queued);
  Ok(invocation)
 }
 pub(crate) fn prepare_reported(&self,handler:u32,arguments:Vec<Value>,options:owned_async::Options)->Result<(Invocation,Queued),Rejected>{
  let admitted=(||{
   if self.closed||self.admission_closed{return Err(Fault::Cancelled);}
   if self.capacity>0&&self.pending()>=self.capacity{return Err(invalid("async Actor mailbox is full"));}
   let signature_idx=self.plan.handler_index(handler)
    .ok_or_else(||invalid("unknown async Handler"))?;
   let signature=&self.plan.contract.handlers[signature_idx];
   if signature.arguments.len()!=arguments.len(){return Err(invalid("async Handler argument count differs"));}
   let mut bytes=0usize;
   for (value,field) in arguments.iter().zip(&signature.arguments){
    if celc_mir::owned_boundary::contains_carrier(&field.shape){
     encode_typed(&field.shape,value).map_err(|error|invalid(error.0))?;
    }else{
     validate_local_value(&field.shape,value)?;
    }
    bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?).ok_or_else(||invalid("mailbox size overflow"))?;
   }
   Ok(bytes)
  })();
  let bytes=match admitted{Ok(ok)=>ok,Err(fault)=>return Err(Rejected{fault,arguments})};
  let reservation=match self.mailbox_quota.as_ref().map(|q|q.reserve(bytes)).transpose(){
   Ok(reservation)=>reservation,Err(fault)=>return Err(Rejected{fault,arguments}),
  };
  let (sender,receiver)=crate::ReplySlot::pair();
  #[cfg(feature="actor-profile")]
  let init_report=CallReport{timing:crate::perf::request::enqueued(),..CallReport::default()};
  #[cfg(not(feature="actor-profile"))]
  let init_report=CallReport::default();
  let report=Arc::new(Mutex::new(init_report));
  let call=VmActorCall::new_slot(handler,arguments,sender);
  #[cfg(windows)]
  let call={let mut call=call;call.reply.note_caller_cpu();call};
  Ok((Invocation{receiver,report:InvocationReport::Shared(Arc::clone(&report))},Queued{
   call,direct_args:None,bytes,options,report:Some(report),reservation
  }))
 }
 pub(crate) fn queue_reported(&mut self,queued:Queued){
  #[cfg(feature="actor-profile")]
  if let Some(report)=&queued.report{
   let mut guard=crate::lock(report);
   if guard.timing.is_none(){
    guard.timing=crate::perf::request::enqueued();
   }
  }
  self.push_queued(queued);
 }
 /// Zero-copy local Actor-to-Actor call: validates arguments without wire
 /// encoding and delivers `Option<Value>` directly on completion.
 pub(crate) fn try_call_local(&mut self,handler:u32,arguments:Vec<Value>,options:owned_async::Options)->Result<LocalInvocation,Rejected>{
  let admitted=(||{
   if self.closed||self.admission_closed{return Err(Fault::Cancelled);}
   if self.capacity>0&&self.pending()>=self.capacity{return Err(invalid("async Actor mailbox is full"));}
   let signature=self.plan.signature(handler)
    .ok_or_else(||invalid("unknown async Handler"))?;
   if signature.arguments.len()!=arguments.len(){return Err(invalid("async Handler argument count differs"));}
   let mut bytes=0usize;
   for (value,field) in arguments.iter().zip(&signature.arguments){
    if celc_mir::owned_boundary::contains_carrier(&field.shape){
     encode_typed(&field.shape,value).map_err(|error|invalid(error.0))?;
    }else{
     validate_local_value(&field.shape,value)?;
    }
    bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?).ok_or_else(||invalid("mailbox size overflow"))?;
   }
   Ok(bytes)
  })();
  let bytes=match admitted{Ok(ok)=>ok,Err(fault)=>return Err(Rejected{fault,arguments})};
  let reservation=match self.mailbox_quota.as_ref().map(|q|q.reserve(bytes)).transpose(){
   Ok(reservation)=>reservation,Err(fault)=>return Err(Rejected{fault,arguments}),
  };
  let (sender,receiver)=crate::ReplySlot::pair();
  let report=Arc::new(Mutex::new(CallReport::default()));
  self.push_queued(Queued{call:VmActorCall::local_slot(handler,arguments,sender),direct_args:None,bytes,options,report:Some(Arc::clone(&report)),reservation});
  Ok(LocalInvocation{receiver,report})
 }
 /// Zero-copy local Actor-to-Actor call with direct completion callback (no
 /// `mpsc::channel`, no `CallReport`, no `local_actor::Driver` thread hop).
 pub(crate) fn plan_uses_wait_any(&self)->bool{self.plan.uses_wait_any}
 pub(crate) fn is_sync_leaf(&self,handler:u32)->bool{self.plan.sync_local_handlers.contains(&handler)}
 #[inline]
 pub(crate) fn is_inline_host_eligible(&self,handler:u32)->bool{
  self.plan.inline_host_handlers.contains(&handler)
 }
 pub(crate) fn try_call_callback(
  &mut self,
  handler:u32,
  arguments:Vec<Value>,
  options:owned_async::Options,
  on_done:impl FnOnce(Result<Option<Value>,Fault>)+Send+'static,
 )->Result<(),Rejected>{
  if self.mailbox_quota.as_ref().is_some_and(|quota|quota.count()>=self.capacity){
   self.purge_cancelled_queued();
  }
  let admitted=(||{
   if self.closed||self.admission_closed{return Err(Fault::Cancelled);}
   if self.capacity>0&&self.pending()>=self.capacity{return Err(invalid("async Actor mailbox is full"));}
   let signature=self.plan.signature(handler)
    .ok_or_else(||invalid("unknown async Handler"))?;
   if signature.arguments.len()!=arguments.len(){return Err(invalid("async Handler argument count differs"));}
   let mut bytes=0usize;
   for (value,field) in arguments.iter().zip(&signature.arguments){
    if celc_mir::owned_boundary::contains_carrier(&field.shape){
     encode_typed(&field.shape,value).map_err(|error|invalid(error.0))?;
    }else{
     validate_local_value(&field.shape,value)?;
    }
    bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?).ok_or_else(||invalid("mailbox size overflow"))?;
   }
   Ok(bytes)
  })();
  let bytes=match admitted{Ok(ok)=>ok,Err(fault)=>return Err(Rejected{fault,arguments})};
  let reservation=match self.mailbox_quota.as_ref().map(|q|q.reserve(bytes)).transpose(){
   Ok(reservation)=>reservation,Err(fault)=>return Err(Rejected{fault,arguments}),
  };
  self.push_queued(Queued{call:VmActorCall::local_callback(handler,arguments,on_done),direct_args:None,bytes,options,report:None,reservation});
  Ok(())
 }
 /// Enqueue a fire-and-forget direct local send without allocating a reply
 /// channel or CallReport. Used by the lock-free MPSC inbox drain path.
 pub(crate) fn admit_direct_send(&mut self,handler:u32,arguments:owned_async::DirectArgs,options:Option<owned_async::Options>,reservation:Option<MailboxReservation>)->Result<(),Fault>{
  if self.closed||self.admission_closed{return Err(Fault::Cancelled);}
  let signature=self.plan.signature(handler)
   .ok_or_else(||invalid("unknown async Handler"))?;
  if signature.arguments.len()!=arguments.len(){return Err(invalid("async Handler argument count differs"));}
  let options=match options{Some(opts)=>opts,None=>self.options.as_ref().clone()};
  let bytes=reservation.as_ref().map_or(0,|r|r.bytes);
  self.push_queued(Queued{call:VmActorCall::fire_and_forget(handler,Vec::new()),direct_args:Some(arguments),bytes,options,report:None,reservation});
  Ok(())
 }
 pub(crate) fn try_inline_scalar_reply(&mut self,handler:u32,args:&[Value],opts:&owned_async::Options)
  ->Option<(Value,crate::eval::Stats)>{
  if !self.can_fast_direct(){return None;}
  let leaf=self.plan.leaf(handler)?;
  let _reservation=self.mailbox_quota.as_ref().map(|quota|quota.reserve_values(args)).transpose().ok()?;
  if self.hot_state.is_some(){
   if !self.plan.retain_scalar_state{return None;}
   let hot=self.hot_state.as_mut().expect("checked hot_state");
   let next_deferred=hot.deferred_revisions.checked_add(u64::from(hot.dirty))?.checked_add(1)?;
   if hot.revision.checked_add(next_deferred).is_none_or(|r|r>=u64::MAX-1){
    return None;
   }
   hot.sync_for_host_values();
   let (reply,stats,modified)=leaf.eval_reply_checked(&self.image,&mut hot.values,args,opts)?;
   hot.deferred_revisions=next_deferred;
   hot.dirty=false;
   hot.previous=None;
   hot.state_modified|=modified;
   self.last_stats=stats;
   return Some((reply,stats));
  }
  let out=self.store.try_inline_scalar(&self.plan.contract,&self.image,|state|{
   leaf.eval_reply(&self.image,state,args,opts)
  })?;
  self.last_stats=out.1;
  Some(out)
 }
 pub(crate) fn try_inline_scalar_wire_reply(&mut self,handler:u32,args:&[Value],opts:&owned_async::Options)
  ->Option<Invocation>{
  let out_shape=self.plan.signature(handler)?.output.clone()?;
  #[cfg(feature="actor-profile")]
  let mut timing=crate::perf::request::enqueued().map(|mut t|{
   t.dequeued=Some(t.enqueued);
   t.dequeued_on_caller=true;
   t
  });
  #[cfg(feature="actor-profile")]
  let (val,stats)=crate::perf::request::poll(timing.as_deref_mut(),||self.try_inline_scalar_reply(handler,args,opts))?;
  #[cfg(not(feature="actor-profile"))]
  let (val,stats)=self.try_inline_scalar_reply(handler,args,opts)?;
  #[cfg(feature="actor-profile")]
  if let Some(t)=&mut timing{t.handler_done=Some(std::time::Instant::now());}
  let wire=encode_typed_with_digest(&out_shape,self.plan.output_wire_digest(handler),&val).ok()?;
  self.record_unreported_stats();
  #[cfg(feature="actor-profile")]
  if let Some(t)=&mut timing{t.reply_ready=Some(std::time::Instant::now());}
  let report=CallReport{
   stats,
   output:Vec::new(),
   #[cfg(feature="actor-profile")]
   timing,
  };
  Some(Invocation::completed(wire,report))
 }
 pub(crate) fn take_cached_burst(&mut self)->Option<Box<FastBurst>>{
  self.cached_burst.take()
 }
 pub(crate) fn put_cached_burst(&mut self,burst:Option<Box<FastBurst>>){
  if burst.is_some(){self.cached_burst=burst;}
 }
 pub(crate) fn try_inline_local_sync_wire_reply(
  &mut self,handler:u32,args:&[Value],opts:&owned_async::Options,budget:u32,
  send_host:Option<&dyn owned_async::DirectSendHost>,
 )->Result<Option<(Invocation,bool,bool)>,Fault>{
  let eligible=self.plan.sync_local_handlers.contains(&handler)
   ||(send_host.is_some()&&self.is_inline_host_eligible(handler));
  if !eligible||!self.can_fast_direct(){return Ok(None);}
  #[cfg(feature="actor-profile")]
  let mut timing=crate::perf::request::enqueued().map(|mut t|{
   t.dequeued=Some(t.enqueued);
   t.dequeued_on_caller=true;
   t
  });
  #[cfg(feature="actor-profile")]
  let outcome=crate::perf::request::poll(timing.as_deref_mut(),||self.try_run_local_sync_with_host(handler,args,opts,budget,send_host))?;
  #[cfg(not(feature="actor-profile"))]
  let outcome=self.try_run_local_sync_with_host(handler,args,opts,budget,send_host)?;
  match outcome{
   SyncLocalOutcome::Completed(Ok(reply_opt))=>{
    #[cfg(feature="actor-profile")]
    if let Some(t)=&mut timing{t.handler_done=Some(std::time::Instant::now());}
    let out_shape=self.plan.signature(handler).and_then(|s|s.output.as_ref());
    let wire=match (out_shape,reply_opt){
     (Some(shape),Some(val))=>match encode_typed_with_digest(shape,self.plan.output_wire_digest(handler),&val){
      Ok(w)=>w,
      Err(e)=>{
       #[cfg(feature="actor-profile")]
       if let Some(t)=&mut timing{t.reply_ready=Some(std::time::Instant::now());}
       return Ok(Some((Invocation::failed(invalid(e.0),CallReport{stats:self.last_stats,output:Vec::new(),#[cfg(feature="actor-profile")] timing}),true,false)));
      }
     },
     (None,None)=>WireValue::Record(Default::default()),
     _=>{
      #[cfg(feature="actor-profile")]
      if let Some(t)=&mut timing{t.reply_ready=Some(std::time::Instant::now());}
      return Ok(Some((Invocation::failed(invalid("async Actor reply mismatch"),CallReport{stats:self.last_stats,output:Vec::new(),#[cfg(feature="actor-profile")] timing}),true,false)));
     }
    };
    #[cfg(feature="actor-profile")]
    if let Some(t)=&mut timing{t.reply_ready=Some(std::time::Instant::now());}
    let report=CallReport{stats:self.last_stats,output:Vec::new(),#[cfg(feature="actor-profile")] timing};
    Ok(Some((Invocation::completed(wire,report),false,false)))
   }
   SyncLocalOutcome::Completed(Err(fault))=>{
    #[cfg(feature="actor-profile")]
    if let Some(t)=&mut timing{
     let now=std::time::Instant::now();
     t.handler_done=Some(now);
     t.reply_ready=Some(now);
    }
    let report=CallReport{stats:self.last_stats,output:Vec::new(),#[cfg(feature="actor-profile")] timing};
    Ok(Some((Invocation::failed(fault,report),true,false)))
   }
   SyncLocalOutcome::Yielded{handler_id,frame,revision,reservation}=>{
    let (sender,receiver)=crate::ReplySlot::pair();
    let report=Arc::new(Mutex::new(CallReport::default()));
    self.current=Some(Box::new(Active{
     call:VmActorCall::new_slot(handler_id,Vec::new(),sender),
     frame,revision,original:None,failure:None,report:Some(Arc::clone(&report)),turn:None,log_offset:0,_reservation:reservation,
     #[cfg(feature="actor-profile")] timing,
    }));
    self.flush_hot_state();
    Ok(Some((Invocation{receiver,report:InvocationReport::Shared(report)},false,true)))
   }
   SyncLocalOutcome::Fallback=>Ok(None),
  }
 }
 pub(crate) fn attach_current_cancel(&mut self,flag:&Arc<AtomicBool>){
  if let Some(active)=self.current.as_mut(){
   active.frame.set_cancel(Arc::clone(flag));
  }
 }
 pub(crate) fn can_fast_direct(&self)->bool{
  self.live_queued==0&&self.can_reuse_direct_frame()
 }
 fn can_reuse_direct_frame(&self)->bool{
  !self.closed&&!self.admission_closed&&self.current.is_none()
   &&self.queued_upgrade.is_none()&&self.hot_state_eligible()
   &&self.options.cancel.is_none()
   &&self.options.shared.as_ref().is_none_or(|budget|!budget.is_scoped_work())
   &&self.events.as_ref().is_none_or(|(_,journal)|!journal.enabled())
 }
 /// Execute one direct fire-and-forget message inline using a stack-lived
 /// reusable `FastBurst` frame. Returns the arguments to fall back
 /// to the general queued path when the handler is multi-segment or custom.
 /// The caller checks `can_reuse_direct_frame` while it owns the Actor.
 /// Fast path for a fire-and-forget direct scalar leaf message with default
 /// options and no mailbox quota reservation. Caller guarantees `can_fast_direct()`.
 #[inline]
 pub(crate) fn try_run_direct_leaf(
  &mut self,
  handler_id:u32,
  args:&owned_async::DirectArgs,
  budget:u32,
  reported_backend:&mut bool,
 )->Option<u64>{
  if let Some(leaf)=self.plan.leaf(handler_id){
   if self.hot_state.is_none(){
    let signature=self.plan.signature(handler_id)?;
    if signature.arguments.len()!=args.len(){return None;}
    let (revision,original,_)=self.store.snapshot_release(&self.plan.contract).ok()?;
    let WireValue::Record(fields)=original.as_ref() else{return None;};
    let mut values=Vec::with_capacity(self.plan.contract.state.len());
    for field in &self.plan.contract.state{
     let raw=fields.get(&field.id)?;
     values.push(decode_typed(&field.shape,raw).ok()?);
    }
    self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
   }
   self.hot_state.as_mut().unwrap().sync_for_host_values();
   let stats=leaf.run(&self.image,self.hot_state.as_mut().unwrap(),args.as_slice(),budget,self.options.as_ref())?;
   self.last_stats=stats;
   if *reported_backend{
    if let Some(total)=&mut self.unreported_stats{total.merge_usage(&self.last_stats);}
    else{self.record_unreported_stats();}
   }else{
    self.record_unreported_stats();
    *reported_backend=true;
   }
   if let Some((id,j))=&self.events{
    if j.trace.is_enabled(){
     j.trace.record(*id,"receive",Some(handler_id));
     j.trace.record(*id,"complete",Some(handler_id));
    }
   }
   return Some(stats.fuel_used.max(1));
  }
  let pj=self.plan.pure_jit(handler_id)?;
  if pj.arg_count!=args.len()||budget<64{return None;}
  let effective=self.options.as_ref();
  if effective.shared.is_some()||effective.max_depth==0||effective.max_memory_bytes==0{return None;}
  if self.hot_state.is_none(){
   let (revision,original,_)=self.store.snapshot_release(&self.plan.contract).ok()?;
   let WireValue::Record(fields)=original.as_ref() else{return None;};
   let mut values=Vec::with_capacity(self.plan.contract.state.len());
   for field in &self.plan.contract.state{
    let raw=fields.get(&field.id)?;
    values.push(decode_typed(&field.shape,raw).ok()?);
   }
   self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
  }
  let jit_opts=crate::eval::Options{
   max_depth:effective.max_depth,
   max_memory_bytes:effective.max_memory_bytes,
   max_output_bytes:effective.max_output_bytes,
   cancel:effective.cancel.clone(),
   deadline:effective.deadline,
  };
  let state_len=self.plan.contract.state.len();
  let use_slim=!pj.has_output
   &&state_len>0
   &&(!self.plan.retain_scalar_state||state_len>8);
  let can_in_place=!pj.has_output
   &&state_len>0
   &&{let hot=self.hot_state.as_ref().unwrap();hot.deferred_revisions==0||hot.dirty};
  let mut stats=if use_slim && self.hot_state.as_mut().unwrap().ensure_native_slim(&self.plan.contract).is_some(){
   let hot=self.hot_state.as_mut().unwrap();
   let slim=hot.native.as_deref_mut().unwrap();
   let outcome=pj.compiled.run_direct_slim_state(
    &pj.seg_name,slim,args.as_slice(),
    &jit_opts,Some(u64::from(budget)),
   )?;
   if outcome.error.is_some()||!outcome.output.is_empty(){return None;}
   hot.values_stale=true;
   hot.dirty=true;
   hot.state_modified=true;
   outcome.stats
  }else if can_in_place{
   let hot=self.hot_state.as_mut().unwrap();
   hot.sync_for_host_values();
   let outcome=pj.compiled.run_direct_state_update(
    &pj.seg_name,&mut hot.values,args.as_slice(),
    &jit_opts,Some(u64::from(budget)),
   )?;
   if outcome.error.is_some()||!outcome.output.is_empty(){return None;}
   if outcome.reply.is_none(){
    hot.dirty=true;hot.state_modified=true;
    if self.plan.retain_scalar_state{
     self.validate_scalar_hot_values(&self.hot_state.as_ref().unwrap().values).ok()?;
    }
   }else{
    let Some(Value::Record(values))=outcome.reply else{return None;};
    if values.len()!=state_len{return None;}
    self.update_hot_values(values).ok()?;
   }
   outcome.stats
  }else{
   self.hot_state.as_mut().unwrap().materialize_values_if_stale();
   let outcome=pj.compiled.run_with_host_split(
    &pj.seg_name,&self.hot_state.as_ref().unwrap().values,args.as_slice(),
    &jit_opts,None,false,Some(u64::from(budget)),
    ||crate::eval::Outcome{
     reply:None,output:Vec::new(),stats:crate::eval::Stats::default(),
     error:Some(crate::eval::Error::InvalidPlan("direct pure jit fallback".into())),
    },
   )?;
   if outcome.error.is_some()||!outcome.output.is_empty(){return None;}
   let Some(Value::Record(mut values))=outcome.reply else{return None;};
   if pj.has_output&&!values.is_empty(){values.remove(0);}
   if !pj.has_output&&state_len==0{values.clear();}
   if values.len()!=state_len{return None;}
   self.update_hot_values(values).ok()?;
   outcome.stats
  };
  stats.backend="cranelift-jit";
  stats.jit_frames="native-stack";
  self.last_stats=stats;
  if *reported_backend{
   if let Some(total)=&mut self.unreported_stats{total.merge_usage(&self.last_stats);}
   else{self.record_unreported_stats();}
  }else{
   self.record_unreported_stats();
   *reported_backend=true;
  }
  if let Some((id,j))=&self.events{
   if j.trace.is_enabled(){
    j.trace.record(*id,"receive",Some(handler_id));
    j.trace.record(*id,"complete",Some(handler_id));
   }
  }
  Some(stats.fuel_used.max(1))
 }
 #[inline]
 pub(crate) fn try_run_direct_leaf_flat_batch(
  &mut self,
  handler_id:u32,
  first:Box<crate::cranelift_jit::flat_msg::FlatJitPayload>,
  budget:u32,
  reported_backend:&mut bool,
  mut next_payload:impl FnMut()->Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>,
  mut recycle_payload:impl FnMut(Box<crate::cranelift_jit::flat_msg::FlatJitPayload>),
 )->Result<(u64,Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>),Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>{
  let Some(pj)=self.plan.pure_jit(handler_id) else{return Err(first);};
  if pj.has_output||pj.arg_count!=first.desc.arg_hashes.len()||budget<64{return Err(first);}
  let state_len=self.plan.contract.state.len();
  if state_len==0{return Err(first);}
  let effective=self.options.as_ref();
  if effective.shared.is_some()||effective.max_depth==0||effective.max_memory_bytes==0{return Err(first);}
  let jit_opts=crate::eval::Options{
   max_depth:effective.max_depth,
   max_memory_bytes:effective.max_memory_bytes,
   max_output_bytes:effective.max_output_bytes,
   cancel:effective.cancel.clone(),
   deadline:effective.deadline,
  };
  let (processed,mut stats,leftover)=if self.hot_state.is_none()&&self.plan.retain_scalar_state{
   let mut first_slot=Some(first);
   let inline_res=self.store.try_inline_scalar_batch(&self.plan.contract,&self.image,256,|state|{
    let payload=first_slot.take()?;
    match pj.compiled.run_direct_flat_batch(
     &pj.seg_name,state,payload,&jit_opts,Some(u64::from(budget)),256,&mut next_payload,&mut recycle_payload,
    ){
     Ok(done)=>Some((u64::from(done.0),done)),
     Err(returned)=>{first_slot=Some(returned);None}
    }
   });
   match inline_res{
    Some(done)=>done,
    None=>match first_slot{
     Some(payload)=>return Err(payload),
     None=>return Ok((0,None)),
    },
   }
  }else{
   if self.hot_state.is_none(){
    let Ok((revision,original,_))=self.store.snapshot_release(&self.plan.contract) else{return Err(first);};
    let WireValue::Record(fields)=original.as_ref() else{return Err(first);};
    let mut values=Vec::with_capacity(state_len);
    for field in &self.plan.contract.state{
     let Some(raw)=fields.get(&field.id) else{return Err(first);};
     let Ok(val)=decode_typed(&field.shape,raw) else{return Err(first);};
     values.push(val);
    }
    self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
   }
   {
    let hot=self.hot_state.as_ref().unwrap();
    if hot.deferred_revisions!=0&&!hot.dirty{return Err(first);}
   }
   let hot=self.hot_state.as_mut().unwrap();
   hot.sync_for_host_values();
   let done=pj.compiled.run_direct_flat_batch(
    &pj.seg_name,&mut hot.values,first,&jit_opts,Some(u64::from(budget)),256,next_payload,recycle_payload,
   )?;
   hot.dirty=true;hot.state_modified=true;
   if done.0>1{
    hot.deferred_revisions=hot.deferred_revisions.saturating_add(u64::from(done.0-1));
   }
   if self.plan.retain_scalar_state{
    let _=self.validate_scalar_hot_values(&self.hot_state.as_ref().unwrap().values);
   }
   done
  };
  stats.backend="cranelift-jit";
  stats.jit_frames="native-stack";
  let used=stats.fuel_used.max(u64::from(processed));
  self.last_stats=stats;
  if *reported_backend{
   if let Some(total)=&mut self.unreported_stats{total.merge_usage(&self.last_stats);}
   else{self.record_unreported_stats();}
  }else{
   self.record_unreported_stats();
   *reported_backend=true;
  }
  if let Some((id,j))=&self.events{
   if j.trace.is_enabled(){
    for _ in 0..processed{
     j.trace.record(*id,"receive",Some(handler_id));
     j.trace.record(*id,"complete",Some(handler_id));
    }
   }
  }
  Ok((used,leftover))
 }
 #[inline]
 pub(crate) fn has_send_leaf_hot(&self,handler_id:u32)->bool{
  self.hot_state.is_some()&&(self.plan.leaf(handler_id).is_some()||self.plan.send_leaf(handler_id).is_some())
 }
 #[inline]
 pub(crate) fn try_run_direct_leaf_u64(
  &mut self,
  handler_id:u32,
  arg:u64,
  budget:u32,
  send_host:Option<&dyn owned_async::DirectSendHost>,
  reported_backend:&mut bool,
 )->Option<u64>{
  let leaf=self.plan.leaf(handler_id);
  let send_leaf=if leaf.is_none(){self.plan.send_leaf(handler_id)}else{None};
  if leaf.is_none()&&send_leaf.is_none(){return None;}
  if send_leaf.is_some()&&send_host.is_none(){return None;}
  if self.hot_state.is_none(){
   let signature=self.plan.signature(handler_id)?;
   if signature.arguments.len()!=1{return None;}
   let (revision,original,_)=self.store.snapshot_release(&self.plan.contract).ok()?;
   let WireValue::Record(fields)=original.as_ref() else{return None;};
   let mut values=Vec::with_capacity(self.plan.contract.state.len());
   for field in &self.plan.contract.state{
    let raw=fields.get(&field.id)?;
    values.push(decode_typed(&field.shape,raw).ok()?);
   }
   self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
  }
  self.hot_state.as_mut().unwrap().sync_for_host_values();
  let stats=if let Some(leaf)=leaf{
   leaf.run_u64(&self.image,self.hot_state.as_mut().unwrap(),arg,budget,self.options.as_ref())?
  }else{
   send_leaf.unwrap().run_u64(self.hot_state.as_mut().unwrap(),arg,budget,self.options.as_ref(),send_host.unwrap())?
  };
  self.last_stats=stats;
  if *reported_backend{
   if let Some(total)=&mut self.unreported_stats{total.merge_usage(&self.last_stats);}
   else{self.record_unreported_stats();}
  }else{
   self.record_unreported_stats();
   *reported_backend=true;
  }
  if let Some((id,j))=&self.events{
   if j.trace.is_enabled(){
    j.trace.record(*id,"receive",Some(handler_id));
    j.trace.record(*id,"complete",Some(handler_id));
   }
  }
  Some(stats.fuel_used.max(1))
 }
 #[inline]
 pub(crate) fn try_run_direct_leaf_u64_batch(
  &mut self,
  handler_id:u32,
  first:u64,
  budget:u32,
  send_host:Option<&dyn owned_async::DirectSendHost>,
  reported_backend:&mut bool,
  next_u64:impl FnMut()->Option<u64>,
 )->Result<(u64,Option<u64>),u64>{
  let leaf=self.plan.leaf(handler_id);
  let send_leaf=if leaf.is_none(){self.plan.send_leaf(handler_id)}else{None};
  if leaf.is_none()&&send_leaf.is_none(){return Err(first);}
  if send_leaf.is_some()&&send_host.is_none(){return Err(first);}
  if self.hot_state.is_none(){
   let Some(signature)=self.plan.signature(handler_id) else{return Err(first);};
   if signature.arguments.len()!=1{return Err(first);}
   let Ok((revision,original,_))=self.store.snapshot_release(&self.plan.contract) else{return Err(first);};
   let WireValue::Record(fields)=original.as_ref() else{return Err(first);};
   let mut values=Vec::with_capacity(self.plan.contract.state.len());
   for field in &self.plan.contract.state{
    let Some(raw)=fields.get(&field.id) else{return Err(first);};
    let Ok(val)=decode_typed(&field.shape,raw) else{return Err(first);};
    values.push(val);
   }
   self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
  }
  {
   let hot=self.hot_state.as_ref().unwrap();
   if hot.deferred_revisions!=0&&!hot.dirty{return Err(first);}
  }
  self.hot_state.as_mut().unwrap().sync_for_host_values();
  let (processed,stats,leftover)=if let Some(leaf)=leaf{
   leaf.run_u64_batch(&self.image,self.hot_state.as_mut().unwrap(),first,budget,256,self.options.as_ref(),next_u64)?
  }else{
   send_leaf.unwrap().run_u64_batch(self.hot_state.as_mut().unwrap(),first,budget,256,self.options.as_ref(),send_host.unwrap(),next_u64)?
  };
  if processed>1{
   let hot=self.hot_state.as_mut().unwrap();
   hot.deferred_revisions=hot.deferred_revisions.saturating_add(u64::from(processed-1));
  }
  let used=stats.fuel_used.max(u64::from(processed));
  self.last_stats=stats;
  if *reported_backend{
   if let Some(total)=&mut self.unreported_stats{total.merge_usage(&self.last_stats);}
   else{self.record_unreported_stats();}
  }else{
   self.record_unreported_stats();
   *reported_backend=true;
  }
  if let Some((id,j))=&self.events{
   if j.trace.is_enabled(){
    for _ in 0..processed{
     j.trace.record(*id,"receive",Some(handler_id));
     j.trace.record(*id,"complete",Some(handler_id));
    }
   }
  }
  Ok((used,leftover))
 }
 #[inline]
 pub(crate) fn try_run_direct_leaf_scalars(
  &mut self,
  handler_id:u32,
  scalars:owned_async::InlineScalars,
  budget:u32,
  send_host:Option<&dyn owned_async::DirectSendHost>,
  reported_backend:&mut bool,
 )->Option<u64>{
  let leaf=self.plan.leaf(handler_id);
  let send_leaf=if leaf.is_none(){self.plan.send_leaf(handler_id)}else{None};
  if leaf.is_none()&&send_leaf.is_none(){return None;}
  if send_leaf.is_some()&&send_host.is_none(){return None;}
  if self.hot_state.is_none(){
   let signature=self.plan.signature(handler_id)?;
   let expected_args=if scalars.is_record(){1}else{scalars.len()};
   if signature.arguments.len()!=expected_args{return None;}
   let (revision,original,_)=self.store.snapshot_release(&self.plan.contract).ok()?;
   let WireValue::Record(fields)=original.as_ref() else{return None;};
   let mut values=Vec::with_capacity(self.plan.contract.state.len());
   for field in &self.plan.contract.state{
    let raw=fields.get(&field.id)?;
    values.push(decode_typed(&field.shape,raw).ok()?);
   }
   self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
  }
  self.hot_state.as_mut().unwrap().sync_for_host_values();
  let stats=if let Some(leaf)=leaf{
   leaf.run_scalars(self.hot_state.as_mut().unwrap(),scalars,budget,self.options.as_ref())?
  }else{
   send_leaf.unwrap().run_scalars(self.hot_state.as_mut().unwrap(),scalars,budget,self.options.as_ref(),send_host.unwrap())?
  };
  self.last_stats=stats;
  if *reported_backend{
   if let Some(total)=&mut self.unreported_stats{total.merge_usage(&self.last_stats);}
   else{self.record_unreported_stats();}
  }else{
   self.record_unreported_stats();
   *reported_backend=true;
  }
  if let Some((id,j))=&self.events{
   if j.trace.is_enabled(){
    j.trace.record(*id,"receive",Some(handler_id));
    j.trace.record(*id,"complete",Some(handler_id));
   }
  }
  Some(stats.fuel_used.max(1))
 }
 pub(crate) fn run_direct_fast(
  &mut self,
  handler_id:u32,
  args:owned_async::DirectArgs,
  options:Option<&owned_async::Options>,
  budget:u32,
  send_host:Option<&dyn owned_async::DirectSendHost>,
  burst:&mut Option<Box<FastBurst>>,
 )->Result<Poll,owned_async::DirectArgs>{
  if options.and_then(|opts|opts.shared.as_ref()).is_some_and(|budget|budget.is_scoped_work()){
   return Err(args);
  }
  let state_len=self.plan.contract.state.len();
  // Ensure `hot_state` is loaded once per burst.
  if self.hot_state.is_none(){
   if !self.plan.signature(handler_id).is_some_and(|signature|signature.arguments.len()==args.len()){
    return Err(args);
   }
   let Ok((revision,original,_))=self.store.snapshot_release(&self.plan.contract) else{return Err(args);};
   let WireValue::Record(fields)=original.as_ref() else{return Err(args);};
   let mut values=Vec::with_capacity(state_len);
   for field in &self.plan.contract.state{
    let Some(raw)=fields.get(&field.id) else{return Err(args);};
    let Ok(val)=decode_typed(&field.shape,raw) else{return Err(args);};
    values.push(val);
   }
   self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
  }
  // Leaves validate their inputs without needing the reusable frame's signature.
  // This also covers the head of the FIFO after host admission folds direct mail.
  if let Some(leaf)=self.plan.leaf(handler_id){
   let effective=options.unwrap_or(self.options.as_ref());
   self.hot_state.as_mut().unwrap().sync_for_host_values();
   if let Some(stats)=leaf.run(&self.image,self.hot_state.as_mut().unwrap(),args.as_slice(),budget,effective){
    self.last_stats=stats;
    self.record_unreported_stats();
    if let Some((id,j))=&self.events{
     j.trace.record(*id,"receive",Some(handler_id));j.trace.record(*id,"complete",Some(handler_id));
    }
    return Ok(Poll::Finished{handler_id,committed:true,has_waiter:false});
   }
  }
  if state_len>0 && (!self.plan.retain_scalar_state||state_len>8){
   let effective=options.unwrap_or(self.options.as_ref());
   if effective.shared.is_none() && effective.max_depth>0 && effective.max_memory_bytes>0 && budget>=64{
    if let Some(pj)=self.plan.pure_jit(handler_id){
     if !pj.has_output && pj.arg_count==args.len(){
      let arg_ok=self.plan.signature(handler_id).is_some_and(|sig|{
       args.as_slice().iter().zip(&sig.arguments).all(|(v,f)|{
        !celc_mir::owned_boundary::contains_carrier(&f.shape) && validate_local_value(&f.shape,v).is_ok()
       })
      });
      if arg_ok && self.hot_state.as_mut().unwrap().ensure_native_slim(&self.plan.contract).is_some(){
       let jit_opts=crate::eval::Options{
        max_depth:effective.max_depth,
        max_memory_bytes:effective.max_memory_bytes,
        max_output_bytes:effective.max_output_bytes,
        cancel:effective.cancel.clone(),
        deadline:effective.deadline,
       };
       let hot=self.hot_state.as_mut().unwrap();
       let slim=hot.native.as_deref_mut().unwrap();
       if let Some(outcome)=pj.compiled.run_direct_slim_state(&pj.seg_name,slim,args.as_slice(),&jit_opts,Some(u64::from(budget))){
        if outcome.error.is_none() && outcome.output.is_empty(){
         hot.values_stale=true;
         hot.dirty=true;
         hot.state_modified=true;
         let mut stats=outcome.stats;
         stats.backend="cranelift-jit";
         stats.jit_frames="native-stack";
         self.last_stats=stats;
         self.record_unreported_stats();
         if let Some((id,j))=&self.events{
          j.trace.record(*id,"receive",Some(handler_id));j.trace.record(*id,"complete",Some(handler_id));
         }
         return Ok(Poll::Finished{handler_id,committed:true,has_waiter:false});
        }
       }
      }
     }
    }
   }
  }
  self.hot_state.as_mut().unwrap().materialize_values_if_stale();
  let reuse_hit=burst.as_ref().is_some_and(|b|b.handler_id==handler_id&&b.frame.code_image_is(&self.image));
  let (arguments,has_output)=if reuse_hit{
   let b=burst.as_ref().unwrap();
   (b.arguments,b.has_output)
  }else{
   let Some(signature)=self.plan.signature(handler_id) else{return Err(args);};
   (signature.arguments.len(),signature.output.is_some())
  };
  if arguments!=args.len(){return Err(args);}
  if reuse_hit{
   let hot=self.hot_state.as_ref().unwrap();
   let b=burst.as_mut().unwrap();
   let effective=match options{
    Some(custom)=>{b.frame.adopt_options(custom);b.custom_options=true;custom},
    None=>{
     if b.custom_options{b.frame.adopt_options(self.options.as_ref());b.custom_options=false;}
     self.options.as_ref()
    }
   };
   if let Err((_,args))=b.frame.reset_reusable_owned(&hot.values,args,effective){
    *burst=None;
    return Err(args);
   }
  }else{
   let Some(plan)=self.plan.handlers.get(&handler_id) else{return Err(args);};
   if !owned_async::Frame::is_single_segment_complete(plan){return Err(args);}
   let hot=self.hot_state.as_ref().unwrap();
   let mut params=Vec::with_capacity(hot.values.len()+args.len());
   params.extend(hot.values.iter().cloned());
   params.extend(args.as_slice().iter().cloned());
   let buffers=self.spare_buffers.take().map(|b|*b).unwrap_or_default();
   let custom_options=options.is_some();
   let frame_opts=options.unwrap_or(self.options.as_ref()).clone();
   let Ok(mut frame)=owned_async::Frame::with_executable_owned_reusing(
    Arc::clone(&self.image),Arc::clone(plan),params,frame_opts,buffers
   ) else{return Err(args);};
   frame.set_reusable(true);
   *burst=Some(Box::new(FastBurst{handler_id,frame,custom_options,arguments,has_output,reported_backend:false,sync_local_ready:false,sync_local_needs_host:false,arg_shapes:Box::new([])}));
  }
  if let Some((id,j))=&self.events{j.trace.record(*id,"receive",Some(handler_id));}
  if let Some(h)=send_host{h.set_turn_scope(Some(burst.as_ref().unwrap().frame.task_lifetime()));}
  let step=burst.as_mut().unwrap().frame.poll_with_send(budget,send_host);
  match step{
   owned_async::Poll::Complete(reply)=>{
    let b=burst.as_mut().unwrap();
    self.last_stats=b.frame.statistics();self.collect_unreported_output(&b.frame);self.record_fast_stats(b);
    let committed=match reply{
     Some(Value::Record(mut values))=>{
      if has_output&&!values.is_empty(){values.remove(0);}
      if !has_output&&state_len==0{values.clear();}
      if values.len()==state_len{
       match self.update_hot_values(values){
        Ok(())=>true,
        Err(error)=>{self.last_failure=Some(Box::new(error));false}
       }
      }else{
       self.last_failure=Some(Box::new(invalid("Actor state field count mismatch")));
       false
      }
     }
     _=>{
      self.last_failure=Some(Box::new(invalid("async Actor did not return candidate state")));
      false
     }
    };
    if let Some((id,j))=&self.events{j.trace.record(*id,if committed{"complete"}else{"failure"},Some(handler_id));}
    Ok(Poll::Finished{handler_id,committed,has_waiter:false})
   }
   owned_async::Poll::Yielded=>{
    let mut b=burst.take().unwrap();
    b.frame.set_reusable(false);
    let rev=self.hot_state.as_ref().unwrap().revision;
    self.current=Some(Box::new(Active{
     call:VmActorCall::fire_and_forget(handler_id,Vec::new()),
     frame:b.frame,revision:rev,original:None,failure:None,report:None,turn:None,log_offset:0,_reservation:None,
     #[cfg(feature="actor-profile")]
     timing:None,
    }));
    Ok(Poll::Yielded)
   }
   owned_async::Poll::Awaiting(ticket)=>{
    let mut b=burst.take().unwrap();
    b.frame.set_reusable(false);
    let rev=self.hot_state.as_ref().unwrap().revision;
    self.current=Some(Box::new(Active{
     call:VmActorCall::fire_and_forget(handler_id,Vec::new()),
     frame:b.frame,revision:rev,original:None,failure:None,report:None,turn:None,log_offset:0,_reservation:None,
     #[cfg(feature="actor-profile")]
     timing:None,
    }));
    Ok(Poll::Awaiting(ticket))
   }
   owned_async::Poll::Failed(error)=>{
    let frame=&burst.as_ref().unwrap().frame;
    self.last_stats=frame.statistics();self.collect_unreported_output(frame);self.record_unreported_stats();
    *burst=None;
    self.last_failure=Some(Box::new(fault(&error)));
    if let Some((id,j))=&self.events{j.trace.record(*id,"failure",Some(handler_id));}
    Ok(Poll::Finished{handler_id,committed:false,has_waiter:false})
   }
  }
 }
 fn start(&mut self,mut call:VmActorCall,options:owned_async::Options,report:Option<Arc<Mutex<CallReport>>>)->Result<Active,(VmActorCall,Fault)>{
  let _profile=crate::perf::Span::new(crate::perf::Stage::ActorStart);
  let arguments=call.arguments.len();
  let use_hot=call.reply.is_discard()&&self.hot_state.is_some();
  if !use_hot&&self.hot_state.is_some(){self.flush_hot_state();}
  else if let Some(hot)=self.hot_state.as_mut(){hot.materialize_values_if_stale();}
  let buffers=self.spare_buffers.take().map(|b|*b).unwrap_or_default();
  let result=(||{
   let plan=self.plan.handlers.get(&call.handler_id).cloned().ok_or_else(||invalid("Handler plan missing"))?;
   let (revision,original,image)=if let Some(hot)=self.hot_state.as_ref(){
    for value in &hot.values{call.arguments.push(value.clone());}
    (hot.revision,None,Arc::clone(&self.image))
   }else{
    let (revision,original,image)=self.store.snapshot_release(&self.plan.contract)?;
    let WireValue::Record(fields)=original.as_ref() else{return Err(invalid("async state must be a record"));};
    for field in &self.plan.contract.state{
     call.arguments.push(decode_typed(&field.shape,fields.get(&field.id).ok_or_else(||invalid("async state field missing"))?)
      .map_err(|error|invalid(error.0))?);
    }
    (revision,Some(original),image)
   };
   let states=call.arguments.len()-arguments;call.arguments.rotate_right(states);
   let params=std::mem::take(&mut call.arguments);
   let frame=match owned_async::Frame::with_executable_owned_reusing(image,plan,params,options,buffers){
    Ok(frame)=>frame,
    Err((error,mut restored))=>{
     if restored.len()==arguments+states{restored.rotate_left(states);restored.truncate(arguments);call.arguments=restored;}
     return Err(fault(&error));
    }
   };
   Ok((frame,revision,original))
  })();
  match result{
   Ok((mut frame,revision,original))=>{let turn=self.event_turn(&frame,call.handler_id);if turn.is_some(){frame.trace_terminal();}Ok(Active{call,frame,revision,original,failure:None,report,turn,log_offset:0,_reservation:None,#[cfg(feature="actor-profile")] timing:None})}
   Err(fault)=>{call.arguments.truncate(arguments);Err((call,fault))},
  }
 }
 fn finish(&mut self,result:Result<Option<Value>,Fault>)->Poll{
  let mut active=self.current.take().expect("active async turn");
  #[cfg(feature="actor-profile")]
  if let Some(timing)=&mut active.timing{timing.handler_done=Some(std::time::Instant::now());}
  if let Some((id,j))=&self.events{j.trace.record(*id,if result.is_ok(){"complete"}else{"failure"},Some(active.call.handler_id));}
  if let Some(buffers)=active.frame.take_spare_buffers(){
   if let Some(previous)=self.spare_buffers.replace(Box::new(buffers)){(*previous).recycle();}
  }
  self.flush_logs(&mut active);let execution_failed=result.is_err();
  self.last_stats=active.frame.statistics();
  if let Some(report)=&active.report{*crate::lock(report)=CallReport{stats:self.last_stats,output:active.frame.take_output(),#[cfg(feature="actor-profile")] timing:None};}
  else{self.collect_unreported_output(&active.frame);self.record_unreported_stats();}
  let handler=active.call.handler_id;
  if active.call.reply.is_discard()&&self.hot_state_eligible(){
   let result=result.and_then(|reply|{
    let Some(Value::Record(mut values))=reply else{return Err(invalid("async Actor did not return candidate state"));};
    let signature=self.plan.signature(handler).ok_or_else(||invalid("Handler missing"))?;
    if signature.output.is_some()&&!values.is_empty(){values.remove(0);}
    if signature.output.is_none()&&self.plan.contract.state.is_empty(){values.clear();}
    if values.len()!=self.plan.contract.state.len(){return Err(invalid("Actor state field count mismatch"));}
    if self.hot_state.is_some(){
     self.update_hot_values(values)?;
    }else{
     self.validate_scalar_hot_values(&values)?;
     self.hot_state=Some(Box::new(HotState::new(active.revision,active.original.take().expect("active original snapshot"),values,true)));
    }
    Ok(())
   });
   if let Err(error)=&result{self.publish_failure(&active,error,if execution_failed{"execute"}else{"commit"});}
   self.last_failure=result.as_ref().err().cloned().map(Box::new);
   return Poll::Finished{handler_id:handler,committed:result.is_ok(),has_waiter:false};
  }
  if active.call.reply.is_local(){
   let result=result.and_then(|reply|{
    let _profile=crate::perf::Span::new(crate::perf::Stage::Commit);
    let Some(Value::Record(mut values))=reply else{return Err(invalid("async Actor did not return candidate state"));};
    let signature=self.plan.signature(handler).ok_or_else(||invalid("Handler missing"))?;
    let reply=if signature.output.is_some(){
     if values.is_empty(){return Err(invalid("async Actor reply missing"));}
     Some(values.remove(0))
    }else{None};
    if signature.output.is_none()&&self.plan.contract.state.is_empty(){values.clear();}
    let completed=Completed{reply,state:values};
    self.store.commit_async_local(&self.plan.contract,&self.image,handler,active.revision,active.original.take().expect("active original snapshot"),completed)
   });
   if let Err(error)=&result{self.publish_failure(&active,error,if execution_failed{"execute"}else{"commit"});}
   self.last_failure=result.as_ref().err().cloned().map(Box::new);
   let has_waiter=!active.call.reply.is_callback();
   let committed=result.is_ok();active.call.reply.send_local(result);
   return Poll::Finished{handler_id:handler,committed,has_waiter};
  }
  let has_waiter=!active.call.reply.is_discard();
  let result=result.and_then(|reply|{
   let _profile=crate::perf::Span::new(crate::perf::Stage::Commit);
   let Some(Value::Record(mut values))=reply else{return Err(invalid("async Actor did not return candidate state"));};
   let signature=self.plan.signature(handler).ok_or_else(||invalid("Handler missing"))?;
   let reply=if signature.output.is_some(){
    if values.is_empty(){return Err(invalid("async Actor reply missing"));}
    Some(values.remove(0))
   }else{None};
   if signature.output.is_none()&&self.plan.contract.state.is_empty(){values.clear();}
   let completed=Completed{reply,state:values};
   self.store.commit_async(&self.plan.contract,&self.image,handler,active.revision,active.original.take().expect("active original snapshot"),completed)
  });
  if let Err(error)=&result{self.publish_failure(&active,error,if execution_failed{"execute"}else{"commit"});}
  self.last_failure=result.as_ref().err().cloned().map(Box::new);
  let committed=result.is_ok();
  #[cfg(all(feature="actor-profile",windows))]
  let mut send_timing=None;
  #[cfg(feature="actor-profile")]
  if let (Some(mut timing),Some(report))=(active.timing.take(),&active.report){
   timing.reply_ready=Some(std::time::Instant::now());
   #[cfg(windows)]
   {send_timing=timing.send.clone();}
   crate::lock(report).timing=Some(timing);
  }
  #[cfg(all(feature="actor-profile",windows))]
  if let Some(timing)=&send_timing{timing.start();}
  let _=active.call.reply.send(result);
  #[cfg(all(feature="actor-profile",windows))]
  if let Some(timing)=&send_timing{timing.end();}
  Poll::Finished{handler_id:handler,committed,has_waiter}
 }
 pub fn poll(&mut self,budget:u32)->Poll{
  self.poll_with_send(budget,None)
 }
 pub(crate) fn poll_with_send(&mut self,budget:u32,send_host:Option<&dyn owned_async::DirectSendHost>)->Poll{
  self.poll_with_send_burst(budget,send_host,&mut None)
 }
 pub(crate) fn poll_with_send_burst(&mut self,budget:u32,send_host:Option<&dyn owned_async::DirectSendHost>,burst:&mut Option<Box<FastBurst>>)->Poll{
  if self.closed{return Poll::Idle;}
  self.apply_pending_upgrade();
  if self.current.is_none(){
   let Some(mut queued)=self.pop_queued() else{return Poll::Idle;};
   #[cfg(feature="actor-profile")]
   let mut timing={
    let mut timing=queued.report.as_ref().and_then(|report|crate::lock(report).timing.take());
    if let Some(timing)=&mut timing{
     timing.dequeued=Some(std::time::Instant::now());
     timing.dequeued_on_caller=timing.caller==std::thread::current().id();
    }
    timing
   };
   self.last_stats=Default::default();
   self.remember_options(&queued.options);
   let mut reservation=queued.reservation;
   if let Some(slot)=reservation.as_mut(){slot.start();}
   // Host admission can merge older direct messages into this FIFO. Run
   // the head with the same reusable frame while the tail stays in order.
   if queued.call.reply.is_discard()&&queued.report.is_none()&&self.can_reuse_direct_frame(){
    let options=if queued.options.cancel.is_none()&&queued.options.same_detached_limits(self.options.as_ref()){
     None
    }else{Some(&queued.options)};
    let args=queued.direct_args.take().unwrap_or_else(||owned_async::DirectArgs::from_vec(std::mem::take(&mut queued.call.arguments)));
    match self.run_direct_fast(queued.call.handler_id,args,options,budget,send_host,burst){
     Ok(polled)=>{
      if matches!(&polled,Poll::Awaiting(_)|Poll::Yielded){self.attach_active_mailbox(reservation);}
      return polled;
     }
     Err(args)=>queued.call.arguments=args.into_vec(),
    }
   }
   if self.can_reuse_direct_frame()
    &&!queued.options.shared.as_ref().is_some_and(|b|b.is_scoped_work())
    &&queued.options.deadline.is_none_or(|at|std::time::Instant::now()<at)
    &&!queued.options.cancel.as_ref().is_some_and(|c|c.load(Ordering::Acquire))
   {
    if let Some(leaf)=self.plan.leaf(queued.call.handler_id){
     let handler_id=queued.call.handler_id;
     let args=queued.direct_args.as_ref().map_or(queued.call.arguments.as_slice(),|a|a.as_slice());
     let outcome=if let Some(hot)=self.hot_state.as_mut(){
      hot.sync_for_host_values();
      leaf.eval(&self.image,&mut hot.values,args,budget,&queued.options).inspect(|_res|{hot.dirty=true;hot.state_modified=true;})
     }else{
      self.store.try_inline_scalar(&self.plan.contract,&self.image,|state|
       leaf.eval(&self.image,state,args,budget,&queued.options))
     };
     if let Some((reply_opt,stats))=outcome{
      self.last_stats=stats;
      if let Some(report)=&queued.report{
       #[cfg(feature="actor-profile")]
       if let Some(t)=&mut timing{
        let now=std::time::Instant::now();
        t.handler_done=Some(now);
        t.reply_ready=Some(now);
       }
       *crate::lock(report)=CallReport{
        stats,
        #[cfg(feature="actor-profile")]
        timing,
        ..CallReport::default()
       };
      }else{
       self.record_unreported_stats();
      }
      if let Some((id,j))=&self.events{
       j.trace.record(*id,"receive",Some(handler_id));
       j.trace.record(*id,"complete",Some(handler_id));
      }
      let has_waiter=if queued.call.reply.is_local(){
       let hw=!queued.call.reply.is_callback();
       queued.call.reply.send_local(Ok(reply_opt));
       hw
      }else{
       let wire=match reply_opt{
        None=>WireValue::Null,
        Some(Value::U64(v))=>WireValue::U64(v),
        Some(Value::I64(v))=>WireValue::I64(v),
        Some(Value::Bool(b))=>WireValue::Bool(b),
        Some(_)=>unreachable!("actor-scalar-leaf only returns scalar or unit"),
       };
       let hw=!queued.call.reply.is_discard();
       let _=queued.call.reply.send(Ok(wire));
       hw
      };
      return Poll::Finished{handler_id,committed:true,has_waiter};
     }
    }
   }
   if let Some((id,j))=&self.events{j.trace.record(*id,"receive",Some(queued.call.handler_id));}
   if let Some(args)=queued.direct_args.take(){queued.call.arguments=args.into_vec();}
   match self.start(queued.call,queued.options,queued.report){
    Ok(mut active)=>{
     active._reservation=reservation;
     #[cfg(feature="actor-profile")]
     {active.timing=timing;}
     self.current=Some(Box::new(active));
    },
    Err((call,fault))=>{
     self.last_failure=Some(Box::new(fault.clone()));let handler=call.handler_id;
     if let Some((id,journal))=&self.events{if journal.enabled(){
      let turn=crate::service_events::Turn{actor_id:*id,actor_type:self.plan.contract.actor_type_id,handler_id:handler,handler:self.plan.signature(handler).map_or_else(||handler.to_string(),|h|crate::service_events::clipped(&h.name,512)),invocation:0,version:self.image.version,schema:self.image.state_schema,release:self.image.release_id,native:self.plan.handlers.get(&handler).is_some_and(|exe|exe.native_enabled())};
      journal.publish(turn,crate::service_events::Kind::Failure{error:crate::service_events::clipped(&format!("{fault:?}"),4096),phase:"admission",stack:vec![]});
     }}
     if let Some((id,j))=&self.events{j.trace.record(*id,"failure",Some(handler));}
     let has_waiter=!call.reply.is_discard();
     call.reply.send_error(fault);return Poll::Finished{handler_id:handler,committed:false,has_waiter};
    }
   }
  }
  let active=self.current.as_mut().unwrap();
  if let Some(fault)=active.failure.take(){return self.finish(Err(fault));}
  if let Some(h)=send_host{h.set_turn_scope(Some(active.frame.task_lifetime()));}
  let step={
   let _profile=crate::perf::Span::new(crate::perf::Stage::Run);
   #[cfg(feature="actor-profile")]
   {crate::perf::request::poll(active.timing.as_deref_mut(),||active.frame.poll_with_send(budget,send_host))}
   #[cfg(not(feature="actor-profile"))]
   {active.frame.poll_with_send(budget,send_host)}
  };
  // The frame has yielded or parked, so this copies new bytes without
  // holding a scheduler thread in stderr I/O or waiting for turn completion.
  if self.current.as_ref().is_some_and(|active|active.turn.is_some()){let mut active=self.current.take().unwrap();self.flush_logs(&mut active);self.current=Some(active);}
  match step{
   owned_async::Poll::Yielded=>Poll::Yielded,
   owned_async::Poll::Awaiting(ticket)=>Poll::Awaiting(ticket),
   owned_async::Poll::Complete(reply)=>self.finish(Ok(reply)),
   owned_async::Poll::Failed(error)=>self.finish(Err(fault(&error))),
  }
 }
 pub fn take_request(&mut self)->Option<AwaitRequest>{self.current.as_mut()?.frame.take_request()}
 pub(crate) fn take_partial_write(&mut self)->Option<cel_net::sockets::PartialWrite>{self.current.as_mut()?.frame.take_partial_write()}
 pub(crate) fn set_partial_write(&mut self,partial:cel_net::sockets::PartialWrite){if let Some(active)=self.current.as_mut(){active.frame.set_partial_write(partial);}}
 pub fn resume(&mut self,ticket:AwaitTicket,reply:Option<Value>)->Result<(),owned_async::Error>{
  let active=self.current.as_mut().ok_or(owned_async::Error::NotWaiting)?;
  let result=active.frame.resume(ticket,reply);
  if let Err(error)=&result{if active.frame.is_finished(){active.failure=Some(fault(error));}}
  result
 }
 pub fn resume_direct_tcp_bytes(&mut self,ticket:AwaitTicket,bytes:celc_mir::sum_layout::SharedBytes)->Result<(),owned_async::Error>{
  let active=self.current.as_mut().ok_or(owned_async::Error::NotWaiting)?;
  let result=active.frame.resume_direct_tcp_bytes(ticket,bytes);
  if let Err(error)=&result{if active.frame.is_finished(){active.failure=Some(fault(error));}}
  result
 }
 pub(crate) fn resume_direct_io_reply(&mut self,ticket:AwaitTicket,reply:crate::cranelift_jit::fiber::FiberIoReply)->Result<(),owned_async::Error>{
  let active=self.current.as_mut().ok_or(owned_async::Error::NotWaiting)?;
  let result=active.frame.resume_direct_io_reply(ticket,reply);
  if let Err(error)=&result{if active.frame.is_finished(){active.failure=Some(fault(error));}}
  result
 }
 pub fn cancel_current(&mut self)->bool{
  let cancelled=self.abort_current(Fault::Cancelled);
  if cancelled{self.apply_pending_upgrade();}cancelled
 }
 pub(crate) fn abort_current(&mut self,fault:Fault)->bool{
  let Some(mut active)=self.current.take() else{return false;};
  self.flush_logs(&mut active);self.publish_failure(&active,&fault,"retire");
  self.last_stats=active.frame.statistics();
  if let Some(report)=&active.report{*crate::lock(report)=CallReport{stats:self.last_stats,output:active.frame.take_output(),#[cfg(feature="actor-profile")] timing:active.timing.take()};}
  else{self.collect_unreported_output(&active.frame);self.record_unreported_stats();}
  self.last_failure=Some(Box::new(fault.clone()));active.frame.cancel();let _=active.call.reply.send(Err(fault));true
 }
  /// Eagerly execute one local `request` inline inside the caller's worker
  /// when this Actor is idle and the target Handler is a single-segment pure
  /// turn (no awaits). Reuses `hot_state` and `cached_burst` to avoid per-call
  /// `ActorStore` encode/decode, `Frame` allocation, scheduler enqueue, and
  /// `WaitRegistry` timer registration.
  pub(crate) fn is_sync_local_handler(&self,handler_id:u32)->bool{
  self.plan.sync_local_handlers.contains(&handler_id)
   && self.plan.handlers.get(&handler_id).is_some_and(|p|owned_async::Frame::is_single_segment_complete(p))
 }
 pub(crate) fn try_run_local_sync(
   &mut self,
   handler_id:u32,
   arguments:&[Value],
   options:&owned_async::Options,
   budget:u32,
  )->Result<SyncLocalOutcome,Fault>{
   self.try_run_local_sync_with_host(handler_id,arguments,options,budget,None)
  }
  pub(crate) fn try_run_local_sync_with_host(
   &mut self,
   handler_id:u32,
   arguments:&[Value],
   options:&owned_async::Options,
   budget:u32,
   send_host:Option<&dyn owned_async::DirectSendHost>,
  )->Result<SyncLocalOutcome,Fault>{
   if options.deadline.is_some_and(|d|std::time::Instant::now()>=d){
    return Err(Fault::DeadlineExceeded);
   }
   if !self.can_fast_direct()
    ||options.shared.as_ref().is_some_and(|b|b.is_scoped_work()){
    return Ok(SyncLocalOutcome::Fallback);
   }
   let fast_hit=self.hot_state.is_some()
    &&self.cached_burst.as_ref().is_some_and(|b|b.handler_id==handler_id&&b.sync_local_ready&&(!b.sync_local_needs_host||send_host.is_some())&&b.frame.code_image_is(&self.image));
   if fast_hit{
    let b=self.cached_burst.as_mut().unwrap();
    if b.arg_shapes.len()!=arguments.len(){
     return Err(invalid("async Handler argument count differs"));
    }
    for (value,shape) in arguments.iter().zip(b.arg_shapes.iter()){
     use celc_mir::sum_layout::ValueShape;
     match (shape,value){
      (ValueShape::U64,Value::U64(_))
      |(ValueShape::I64,Value::I64(_))
      |(ValueShape::Bool,Value::Bool(_))=>{}
      (ValueShape::Binary,Value::Bytes(b))
       if b.len()<=celc_mir::sum_layout::max_heap_bytes()=>{}
      (ValueShape::Text,Value::Text(s))
       if s.len()<=celc_mir::sum_layout::max_heap_bytes()=>{}
      _=>validate_local_value(shape,value)?,
     }
    }
    if let Some(q)=self.mailbox_quota.as_ref(){q.check_sync_admit(arguments)?;}
    let has_output=b.has_output;
    let state_len=self.plan.contract.state.len();
    if let Some(h)=send_host{h.set_turn_scope(Some(b.frame.task_lifetime()));}
    if has_output{
     let use_slim=state_len>0&&(!self.plan.retain_scalar_state||state_len>8);
     if use_slim && self.hot_state.as_deref_mut().unwrap().ensure_native_slim(&self.plan.contract).is_some(){
      let hot=self.hot_state.as_deref_mut().unwrap();
      let slim=hot.native.as_deref_mut().unwrap();
      if let Some(step)=b.frame.try_run_pure_acyclic_jit_slim_in_place(slim,arguments,options,budget,send_host){
       match step{
        owned_async::Poll::Complete(ret)=>{
         hot.values_stale=true;
         hot.dirty=true;
         hot.state_modified=true;
         let stats=b.frame.statistics();
         self.last_stats=stats;
         self.record_unreported_stats();
         return Ok(SyncLocalOutcome::Completed(Ok(ret)));
        }
        owned_async::Poll::Failed(error)=>{
         let stats=b.frame.statistics();
         self.last_stats=stats;
         self.record_unreported_stats();
         let fault=fault(&error);
         self.last_failure=Some(Box::new(fault.clone()));
         return Ok(SyncLocalOutcome::Completed(Err(fault)));
        }
        owned_async::Poll::Yielded|owned_async::Poll::Awaiting(_)=>{}
       }
      }
     }
     let hot=self.hot_state.as_deref_mut().unwrap();
     hot.sync_for_host_values();
     if hot.values.len()==state_len{
      if state_len>0&&hot.deferred_revisions!=0&&!hot.dirty{
       hot.previous=Some(hot.values.clone());
      }
      if let Some(step)=b.frame.try_run_pure_acyclic_jit_direct_in_place(&mut hot.values,arguments,options,budget,send_host){
       match step{
        owned_async::Poll::Complete(ret)=>{
         let stats=b.frame.statistics();
         self.last_stats=stats;
         self.record_unreported_stats();
         if state_len>0{
          let hot=self.hot_state.as_deref_mut().unwrap();
          hot.dirty=true;hot.state_modified=true;
         }
         return Ok(SyncLocalOutcome::Completed(Ok(ret)));
        }
        owned_async::Poll::Failed(error)=>{
         let stats=b.frame.statistics();
         self.last_stats=stats;
         self.record_unreported_stats();
         let fault=fault(&error);
         self.last_failure=Some(Box::new(fault.clone()));
         return Ok(SyncLocalOutcome::Completed(Err(fault)));
        }
        owned_async::Poll::Yielded|owned_async::Poll::Awaiting(_)=>{}
       }
      }
     }
    }
   }
   let eligible=fast_hit
    ||self.plan.sync_local_handlers.contains(&handler_id)
    ||(send_host.is_some()&&self.is_inline_host_eligible(handler_id));
   if !eligible{
    return Ok(SyncLocalOutcome::Fallback);
   }
   let (has_output,mut arg_shapes_opt)=if fast_hit{
    (self.cached_burst.as_ref().unwrap().has_output,None)
   }else{
    let signature=self.plan.signature(handler_id)
     .ok_or_else(||invalid("unknown async Handler"))?;
    if signature.arguments.len()!=arguments.len(){
     return Err(invalid("async Handler argument count differs"));
    }
    for (value,field) in arguments.iter().zip(&signature.arguments){
     if celc_mir::owned_boundary::contains_carrier(&field.shape){
      return Ok(SyncLocalOutcome::Fallback);
     }
     validate_local_value(&field.shape,value)?;
    }
    let Some(plan)=self.plan.handlers.get(&handler_id) else{
     return Ok(SyncLocalOutcome::Fallback);
    };
    if !owned_async::Frame::is_single_segment_complete(plan){
     return Ok(SyncLocalOutcome::Fallback);
    }
    if let Some(q)=self.mailbox_quota.as_ref(){q.check_sync_admit(arguments)?;}
    let shapes:Box<[celc_mir::sum_layout::ValueShape]>=signature.arguments.iter().map(|f|f.shape.clone()).collect();
    (signature.output.is_some(),Some((Arc::clone(plan),shapes)))
   };
   let state_len=self.plan.contract.state.len();
   if self.hot_state.is_none(){
    let Ok((revision,original,_))=self.store.snapshot_release(&self.plan.contract) else{
     return Ok(SyncLocalOutcome::Fallback);
    };
    let WireValue::Record(fields)=original.as_ref() else{
     return Ok(SyncLocalOutcome::Fallback);
    };
    let mut values=Vec::with_capacity(state_len);
    for field in &self.plan.contract.state{
     let Some(raw)=fields.get(&field.id) else{return Ok(SyncLocalOutcome::Fallback);};
     let Ok(val)=decode_typed(&field.shape,raw) else{return Ok(SyncLocalOutcome::Fallback);};
     values.push(val);
    }
    self.hot_state=Some(Box::new(HotState::new(revision,original,values,false)));
   }
   let reuse_hit=self.cached_burst.as_ref().is_some_and(|b|b.handler_id==handler_id&&b.frame.code_image_is(&self.image));
   let use_slim_sync=has_output&&state_len>0&&(!self.plan.retain_scalar_state||state_len>8);
   if reuse_hit && use_slim_sync && self.hot_state.as_deref_mut().unwrap().ensure_native_slim(&self.plan.contract).is_some(){
    let b=self.cached_burst.as_mut().unwrap();
    if let Some((_,shapes))=arg_shapes_opt.take(){
     b.arg_shapes=shapes;
     b.sync_local_ready=true;
     b.sync_local_needs_host = !self.plan.sync_local_handlers.contains(&handler_id);
    }
    if let Some(h)=send_host{h.set_turn_scope(Some(b.frame.task_lifetime()));}
    let hot=self.hot_state.as_deref_mut().unwrap();
    let slim=hot.native.as_deref_mut().unwrap();
    if let Some(step)=b.frame.try_run_pure_acyclic_jit_slim_in_place(slim,arguments,options,budget,send_host){
     match step{
      owned_async::Poll::Complete(ret)=>{
       hot.values_stale=true;
       hot.dirty=true;
       hot.state_modified=true;
       self.last_stats=b.frame.statistics();
       self.record_unreported_stats();
       return Ok(SyncLocalOutcome::Completed(Ok(ret)));
      }
      owned_async::Poll::Failed(error)=>{
       self.last_stats=b.frame.statistics();
       self.record_unreported_stats();
       let fault=fault(&error);
       self.last_failure=Some(Box::new(fault.clone()));
       return Ok(SyncLocalOutcome::Completed(Err(fault)));
      }
      owned_async::Poll::Yielded|owned_async::Poll::Awaiting(_)=>{}
     }
    }
   }
   self.hot_state.as_mut().unwrap().materialize_values_if_stale();
   let mut direct_step=None;
   if reuse_hit{
    let hot=self.hot_state.as_ref().unwrap();
    let b=self.cached_burst.as_mut().unwrap();
    if let Some((_,shapes))=arg_shapes_opt{
     b.arg_shapes=shapes;
     b.sync_local_ready=true;
     b.sync_local_needs_host = !self.plan.sync_local_handlers.contains(&handler_id);
    }
    if let Some(h)=send_host{h.set_turn_scope(Some(b.frame.task_lifetime()));}
    if let Some(step)=b.frame.try_run_pure_acyclic_jit_direct(&hot.values,arguments,options,budget,send_host){
     direct_step=Some(step);
    }else{
     // The reusable machine clones each value directly from the original
     // payload once. Do not construct a second owned argument container.
     b.frame.adopt_options(options);
     if b.frame.reset_reusable(&hot.values,arguments,options).is_err(){
      self.cached_burst=None;
      return Ok(SyncLocalOutcome::Fallback);
     }
    }
   }else{
    let (plan,shapes)=arg_shapes_opt.unwrap();
    let hot=self.hot_state.as_ref().unwrap();
    let mut params=Vec::with_capacity(hot.values.len()+arguments.len());
    params.extend(hot.values.iter().cloned());
    params.extend(arguments.iter().cloned());
    let buffers=self.spare_buffers.take().map(|b|*b).unwrap_or_default();
    let Ok(mut frame)=owned_async::Frame::with_executable_owned_reusing(
     Arc::clone(&self.image),plan,params,options.clone(),buffers
    ) else{
     return Ok(SyncLocalOutcome::Fallback);
    };
    frame.set_reusable(true);
    if let Some(h)=send_host{h.set_turn_scope(Some(frame.task_lifetime()));}
    if let Some(step)=frame.try_run_pure_acyclic_jit_direct(&hot.values,arguments,options,budget,send_host){
     direct_step=Some(step);
    }
    let sync_local_needs_host=!self.plan.sync_local_handlers.contains(&handler_id);
    self.cached_burst=Some(Box::new(FastBurst{handler_id,frame,custom_options:false,arguments:arguments.len(),has_output,reported_backend:false,sync_local_ready:true,sync_local_needs_host,arg_shapes:shapes}));
   }
   let was_direct=direct_step.is_some();
   let step=if let Some(step)=direct_step{
    step
   }else{
    self.remember_options(options);
    {if let Some(h)=send_host{h.set_turn_scope(Some(self.cached_burst.as_ref().unwrap().frame.task_lifetime()));}self.cached_burst.as_mut().unwrap().frame.poll_with_send(budget,send_host)}
   };
   match step{
    owned_async::Poll::Complete(reply)=>{
     let frame=&self.cached_burst.as_ref().unwrap().frame;
     self.last_stats=frame.statistics();
     if !was_direct{self.collect_unreported_output(frame);}
     self.record_unreported_stats();
     match reply{
      Some(Value::Record(mut values))=>{
       if has_output&&state_len==0&&values.len()==1{
        if let Some(hot)=self.hot_state.as_deref_mut(){
         if hot.deferred_revisions!=0&&!hot.dirty{hot.previous=Some(Vec::new());}
         hot.dirty=true;hot.state_modified=true;
        }
        return Ok(SyncLocalOutcome::Completed(Ok(values.into_iter().next())));
       }
       if has_output&&state_len==1&&values.len()==2{
        let mut it=values.into_iter();
        let ret=it.next();
        let st=it.next().unwrap();
        let valid=self.validate_scalar_hot_values(std::slice::from_ref(&st));
        if let Err(error)=valid{
         self.last_failure=Some(Box::new(error.clone()));
         return Ok(SyncLocalOutcome::Completed(Err(error)));
        }
        if let Some(hot)=self.hot_state.as_deref_mut(){
         if hot.values.len()==1{
          if hot.deferred_revisions!=0&&!hot.dirty{
           let prev=std::mem::replace(&mut hot.values[0],st);
           hot.previous=Some(vec![prev]);
          }else{
           hot.values[0]=st;
          }
          hot.dirty=true;hot.state_modified=true;
          return Ok(SyncLocalOutcome::Completed(Ok(ret)));
         }
        }
        return Ok(SyncLocalOutcome::Completed(Err(invalid("Actor hot state mismatch"))));
       }
       let ret=if has_output{
        if values.is_empty(){
         let err=invalid("async Actor reply missing");
         self.last_failure=Some(Box::new(err.clone()));
         return Ok(SyncLocalOutcome::Completed(Err(err)));
        }
        Some(values.remove(0))
       }else{None};
       if !has_output&&state_len==0{values.clear();}
       if values.len()==state_len{
        let committed=self.update_hot_values(values).map(|()|ret);
        if let Err(error)=&committed{self.last_failure=Some(Box::new(error.clone()));}
        Ok(SyncLocalOutcome::Completed(committed))
       }else{
        let err=invalid("Actor state field count mismatch");
        self.last_failure=Some(Box::new(err.clone()));
        Ok(SyncLocalOutcome::Completed(Err(err)))
       }
      }
      _=>{
       let err=invalid("async Actor did not return candidate state");
       self.last_failure=Some(Box::new(err.clone()));
       Ok(SyncLocalOutcome::Completed(Err(err)))
      }
     }
    }
    owned_async::Poll::Yielded|owned_async::Poll::Awaiting(_)=>{
     let mut b=self.cached_burst.take().unwrap();
     b.frame.set_reusable(false);
     let rev=self.hot_state.as_ref().unwrap().revision;
     let mut reservation=self.mailbox_quota.as_ref().map(|q|q.reserve(0)).transpose()?;
     if let Some(slot)=reservation.as_mut(){slot.start();}
     Ok(SyncLocalOutcome::Yielded{handler_id,frame:b.frame,revision:rev,reservation})
    }
    owned_async::Poll::Failed(error)=>{
     let frame=&self.cached_burst.as_ref().unwrap().frame;
     self.last_stats=frame.statistics();self.collect_unreported_output(frame);self.record_unreported_stats();
     self.cached_burst=None;
     let f=fault(&error);
     self.last_failure=Some(Box::new(f.clone()));
     Ok(SyncLocalOutcome::Completed(Err(f)))
    }
   }
  }
  pub(crate) fn install_yielded_callback(
   &mut self,
   handler_id:u32,
   frame:owned_async::Frame,
   revision:u64,
   reservation:Option<MailboxReservation>,
   on_done:impl FnOnce(Result<Option<Value>,Fault>)+Send+'static,
  ){
   self.current=Some(Box::new(Active{
    call:VmActorCall::local_callback(handler_id,Vec::new(),on_done),
    frame,revision,original:None,failure:None,report:None,turn:None,log_offset:0,_reservation:reservation,
    #[cfg(feature="actor-profile")]
    timing:None,
   }));
  }
 pub fn shutdown(&mut self){
  self.flush_hot_state();
  self.closed=true;
  if let Some(buffers)=self.spare_buffers.take(){(*buffers).recycle();}
  self.cached_burst=None;
  self.hot_state=None;
  self.last_options=None;
  self.discard_pending_upgrade();self.cancel_current();self.flush_unreported_stats();self.clear_queue();
 }
}
impl Drop for Actor{fn drop(&mut self){self.shutdown();}}

#[cfg(test)]
mod prepared_tests{
 use super::*;
 fn plan(increment:u64,version:u32)->Arc<Plan>{
  let source=format!("actor Counter {{ state {{ total:u64=0 }} Add(value:u64):u64 -> state.total+=value+{increment},return state.total . }}");
  Arc::new(Plan::compile(&celc_parser::parse(&source).unwrap(),"Counter",version).unwrap())
 }
 fn call(actor:&mut Actor)->WireValue{
  let reply=actor.try_call(1,vec![Value::U64(1)]).unwrap();
  for _ in 0..100{if matches!(actor.poll(32),Poll::Finished{committed:true,..}){return reply.recv().unwrap().unwrap();}}
  panic!("Actor did not finish")
 }
 #[test]
 fn folded_direct_messages_reuse_frames_ahead_of_a_query(){
  let source="actor Counter { state { total:u64=0 } Push(v:u64) -> state.total=state.total*10+v . Total():u64 -> return state.total . }";
  let program=celc_parser::parse(source).unwrap();
  let plan=Arc::new(Plan::compile(&program,"Counter",1).unwrap());
  let image=Arc::new(CodeImage::new(1,[1;32],1,()));
  let prepared=celc_actor::local_actor::prepare(&program).unwrap();
  let catalog=Arc::new(crate::local_actor::Catalog::compile(&prepared,Arc::clone(&image)).unwrap());
  let driver=crate::local_actor::Driver::start(std::sync::Weak::new(),catalog,8,None).unwrap();
  let report=driver.handle();
  let options=owned_async::Options{deadline:Some(Instant::now()+std::time::Duration::from_secs(5)),..Default::default()};
  let mut actor=Actor::new(plan,image,8,options).unwrap();
  actor.track_output(Some(report.clone()));
  for value in [2,4]{actor.admit_direct_send(1,owned_async::DirectArgs::One(Value::U64(value)),None,None).unwrap();}
  let reply=actor.try_call(2,vec![]).unwrap();
  actor.admit_direct_send(1,owned_async::DirectArgs::One(Value::U64(8)),None,None).unwrap();
  let mut burst=None;
  let mut expected=crate::eval::Stats::default();
  for _ in 0..2{
   assert!(matches!(actor.poll_with_send_burst(256,None,&mut burst),Poll::Finished{handler_id:1,committed:true,..}));
   assert_eq!(burst.as_ref().map(|burst|burst.handler_id),Some(1));
   expected.merge(&actor.statistics());
  }
  actor.flush_unreported_stats();
  assert_eq!(report.report().stats,expected);
  assert!(matches!(actor.poll_with_send_burst(256,None,&mut burst),Poll::Finished{handler_id:2,committed:true,..}));
  assert_eq!(reply.try_recv().unwrap().unwrap(),WireValue::U64(24));
  assert!(matches!(actor.poll_with_send_burst(256,None,&mut burst),Poll::Finished{handler_id:1,committed:true,..}));
  expected.merge(&actor.statistics());
  actor.flush_unreported_stats();
  assert_eq!(report.report().stats,expected);
 }
 #[test]
 fn handler_lookup_matches_sorted_contract_for_dense_sparse_and_unknown_ids(){
  let dense=plan(0,1);
  assert_eq!(dense.signature(1).unwrap().name,"Add");
  assert!(dense.signature(0).is_none());
  assert!(dense.signature(u32::MAX).is_none());
  assert!(dense.hot_state_eligible);
  let make=|id|HandlerContract{id,name:format!("handler_{id}"),arguments:vec![],output:None};
  let sparse=vec![make(1),make(3),make(99),make(u32::MAX)];
  for id in [0,1,2,3,4,98,99,100,u32::MAX-1,u32::MAX]{
   assert_eq!(handler_index(&sparse,id),sparse.iter().position(|h|h.id==id));
  }
  assert_eq!(handler_index(&[],1),None);
 }
 #[test]
 fn scalar_hot_state_defers_publication_and_preserves_revisions_through_upgrade(){
  let image=Arc::new(CodeImage::new(1,[1;32],1,()));
  let mut actor=Actor::new(plan(0,1),image,8,owned_async::Options::default()).unwrap();
  let opts=owned_async::Options::default();
  assert!(matches!(actor.try_run_local_sync(1,&[Value::U64(1)],&opts,256).unwrap(),SyncLocalOutcome::Completed(Ok(Some(Value::U64(1))))));
  actor.finish_hot_state(true);
  assert!(!actor.hot_state.as_ref().unwrap().dirty);
  let pointer=actor.hot_state.as_deref().unwrap() as *const HotState;
  let revision=actor.snapshot().0;
  assert_eq!(actor.store.snapshot().0,revision-1);
  assert!(matches!(actor.try_run_local_sync(1,&[Value::U64(2)],&opts,256).unwrap(),SyncLocalOutcome::Completed(Ok(Some(Value::U64(3))))));
  actor.finish_hot_state(true);
  assert_eq!(actor.hot_state.as_deref().unwrap() as *const HotState,pointer);
  assert_eq!(actor.store.snapshot().0,revision-1);
  assert_eq!(actor.snapshot().0,revision+1);
  assert_eq!(actor.upgrade_when_idle(plan(10,2),Arc::new(CodeImage::new(2,[2;32],2,()))).unwrap(),revision+2);
  assert!(actor.hot_state.is_none());
  assert!(matches!(actor.try_run_local_sync(1,&[Value::U64(1)],&opts,256).unwrap(),SyncLocalOutcome::Completed(Ok(Some(Value::U64(14))))));
  actor.finish_hot_state(false);
  assert!(actor.hot_state.is_none());
 }
 #[test]
 fn aggregate_hot_state_keeps_prior_revision_when_a_later_candidate_fails(){
  let source=celc_parser::parse(r#"actor Keeper{state{label:String="initial"} Put(label:String) -> state.label=label.}"#).unwrap();
  let plan=Arc::new(Plan::compile(&source,"Keeper",1).unwrap());
  let handler=plan.contract().handlers[0].id;
  let mut actor=Actor::new(plan,Arc::new(CodeImage::new(1,[1;32],1,())),8,owned_async::Options::default()).unwrap();
  let mut burst=None;
  assert!(matches!(actor.run_direct_fast(handler,owned_async::DirectArgs::One(Value::Text("saved".into())),None,256,None,&mut burst),Ok(Poll::Finished{committed:true,..})));
  actor.finish_hot_state(true);
  let saved=actor.snapshot();
  assert_eq!(saved.0,1);
  assert_eq!(actor.store.snapshot().0,0);
  actor.hot_state.as_mut().unwrap().update(vec![Value::Bool(false)]);
  actor.finish_hot_state(true);
  assert!(matches!(actor.take_failure(),Some(Fault::InvalidValue(_))));
  assert_eq!(actor.store.snapshot(),saved);
 }
 #[test]
 fn hot_burst_never_reuses_old_code_after_upgrade(){
  let mut actor=Actor::new(plan(0,1),Arc::new(CodeImage::new(1,[1;32],1,())),8,owned_async::Options::default()).unwrap();
  let mut burst=None;
  assert!(matches!(actor.run_direct_fast(1,owned_async::DirectArgs::One(Value::U64(1)),None,256,None,&mut burst),Ok(Poll::Finished{committed:true,..})));
  actor.flush_hot_state();
  actor.upgrade_when_idle(plan(10,2),Arc::new(CodeImage::new(2,[2;32],2,()))).unwrap();
  assert!(matches!(actor.run_direct_fast(1,owned_async::DirectArgs::One(Value::U64(1)),None,256,None,&mut burst),Ok(Poll::Finished{committed:true,..})));
  actor.flush_hot_state();
  assert_eq!(call(&mut actor),WireValue::U64(23));
 }
 #[test]
 fn rejected_frame_restores_arguments_and_leaves_state_uncommitted(){
  let mut actor=Actor::new(plan(0,1),Arc::new(CodeImage::new(1,[1;32],1,())),8,owned_async::Options::default()).unwrap();
  let (sender,_receiver)=std::sync::mpsc::channel();
  let request=VmActorCall::new(1,vec![Value::U64(3)],sender);
  let options=owned_async::Options{max_memory_bytes:0,..Default::default()};
  match actor.start(request,options,Some(Arc::new(Mutex::new(CallReport::default())))){
   Err((call,Fault::MemoryExceeded))=>assert_eq!(call.arguments,vec![Value::U64(3)]),
   _=>panic!("expected frame admission to reject the memory budget"),
  }
  assert_eq!(call(&mut actor),encode_typed(&celc_mir::sum_layout::ValueShape::U64,&Value::U64(1)).unwrap());
 }
 #[test]
 fn upgrade_uses_new_executable_and_preserves_committed_state(){
  let mut actor=Actor::new(plan(0,1),Arc::new(CodeImage::new(1,[1;32],1,())),8,owned_async::Options::default()).unwrap();
  assert_eq!(call(&mut actor),encode_typed(&celc_mir::sum_layout::ValueShape::U64,&Value::U64(1)).unwrap());
  actor.upgrade_when_idle(plan(10,2),Arc::new(CodeImage::new(2,[2;32],2,()))).unwrap();
  assert_eq!(call(&mut actor),encode_typed(&celc_mir::sum_layout::ValueShape::U64,&Value::U64(12)).unwrap());
  assert_eq!(actor.code_image().version,2);
 }
 #[test]
 fn shell_state_migration_keeps_admitted_mailbox_messages(){
  let mut actor=Actor::new(plan(0,1),Arc::new(CodeImage::new(1,[1;32],1,())),8,owned_async::Options::default()).unwrap();
  assert_eq!(call(&mut actor),WireValue::U64(1));
  let first=actor.try_call(1,vec![Value::U64(20)]).unwrap();
  let second=actor.try_call(1,vec![Value::U64(22)]).unwrap();
  let source="actor Counter { state { total:u64=100, bonus:u64=1 } Add(value:u64):u64 -> state.total += value + state.bonus, state.total . }";
  let next=Arc::new(Plan::compile(&celc_parser::parse(source).unwrap(),"Counter",2).unwrap());
  let replacement=actor.prepare_state_migration(Arc::clone(&next),Arc::new(CodeImage::new(2,[2;32],2,())),|state|
   actor.contract().migrate_state(next.contract(),state).map_err(|error|invalid(error.0))).unwrap();
  actor.swap_replacement(replacement);
  assert_eq!(actor.pending(),2);
  for (receiver,expected) in [(first,22),(second,45)]{
   assert!(matches!(actor.poll(1024),Poll::Finished{committed:true,..}));
   assert_eq!(receiver.recv_timeout(std::time::Duration::from_secs(1)).unwrap().unwrap(),WireValue::U64(expected));
  }
 }
}

#[cfg(test)]
#[test]
fn mailbox_quota_reserves_count_and_bytes_atomically(){
 let quota=Arc::new(MailboxQuota::new(2));
 let half=DEFAULT_MAILBOX_BYTES/2;
 let mut a=quota.reserve(half+1024*1024).unwrap();
 assert!(quota.reserve(half).is_err());
 a.start();
 let b=quota.reserve(half).unwrap();
 assert_eq!(quota.count(),2);
 assert!(quota.reserve(0).is_err());
 drop(a);drop(b);
 assert_eq!(quota.count(),0);
 assert_eq!(quota.used.load(Ordering::Acquire),0);
}

#[cfg(test)]
#[test]
fn queued_leaf_keeps_later_send_behind_ordinary_request(){
 let ast=celc_parser::parse("actor Sink{state{total:u64=0} Add(v:u64) -> state.total+=v. Total():u64 -> return state.total.}").unwrap();
 let plan=Arc::new(Plan::compile(&ast,"Sink",1).unwrap());
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let mut a=Actor::new(plan,image,0,Default::default()).unwrap();
 let msg=|v|owned_async::DirectArgs::One(Value::U64(v));
 a.admit_direct_send(1,msg(7),None,None).unwrap();
 let received=a.try_call(2,vec![]).unwrap();
 a.admit_direct_send(1,msg(9),None,None).unwrap();
 assert!(matches!(a.poll(64),Poll::Finished{handler_id:1,committed:true,..}));
 assert_eq!(a.last_stats.backend,"actor-u64-leaf");
 assert!(matches!(a.poll(64),Poll::Finished{handler_id:2,committed:true,..}));
 assert_eq!(received.try_recv().unwrap().unwrap(),WireValue::U64(7));
 assert!(matches!(a.poll(64),Poll::Finished{handler_id:1,committed:true,..}));
 let final_total=a.try_call(2,vec![]).unwrap();
 assert!(matches!(a.poll(64),Poll::Finished{handler_id:2,committed:true,..}));
 assert_eq!(final_total.try_recv().unwrap().unwrap(),WireValue::U64(16));
}

#[cfg(test)]
#[test]
fn stateless_actor_sync_inline_matches_queued_snapshot_revision(){
 let ast=celc_parser::parse("actor Echo{Ping(x:u64):u64 -> return x+1.}").unwrap();
 let plan=Arc::new(Plan::compile(&ast,"Echo",1).unwrap());
 let image=Arc::new(CodeImage::new(1,[1;32],1,()));
 let opts=owned_async::Options::default();

 // Queued path
 let mut queued=Actor::new(Arc::clone(&plan),Arc::clone(&image),8,opts.clone()).unwrap();
 let rx=queued.try_call(1,vec![Value::U64(41)]).unwrap();
 assert!(matches!(queued.poll(1024),Poll::Finished{committed:true,..}));
 assert_eq!(rx.try_recv().unwrap().unwrap(),WireValue::U64(42));
 let (queued_rev,_)=queued.snapshot();

 // Sync inline fast path
 let mut inline=Actor::new(plan,image,8,opts.clone()).unwrap();
 let out=inline.try_run_local_sync_with_host(1,&[Value::U64(41)],&opts,1024,None).unwrap();
 match out{
  SyncLocalOutcome::Completed(Ok(Some(Value::U64(42))))=>{}
  _=>panic!("expected sync inline completion with 42"),
 }
 inline.flush_hot_state();
 let (inline_rev,_)=inline.snapshot();
 assert_eq!(inline_rev,queued_rev,"stateless sync inline path must advance snapshot revision identically to queued path");
}

#[cfg(test)]
mod cancel_index_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn cancel_index_stays_bounded_on_steady_nonempty_queue() {
        let mut idx = CancelIndex::default();
        let mut queue: VecDeque<Option<(u64, Arc<AtomicBool>)>> = VecDeque::new();
        let mut head_seq: u64 = 0;

        // Pre-fill steady queue depth 16 with distinct cancel flags.
        for _ in 0..16 {
            let seq = head_seq.wrapping_add(queue.len() as u64);
            let flag = Arc::new(AtomicBool::new(false));
            idx.by_flag.entry(Arc::as_ptr(&flag) as usize).or_default().push_back(seq);
            queue.push_back(Some((seq, flag)));
        }

        // Rotate 100,000 calls with distinct cancel flags while never letting the queue become empty.
        for _ in 0..100_000 {
            let seq = head_seq.wrapping_add(queue.len() as u64);
            let flag = Arc::new(AtomicBool::new(false));
            idx.by_flag.entry(Arc::as_ptr(&flag) as usize).or_default().push_back(seq);
            queue.push_back(Some((seq, flag)));

            let popped_seq = head_seq;
            head_seq = head_seq.wrapping_add(1);
            let (_, old_flag) = queue.pop_front().unwrap().unwrap();
            CancelIndex::remove_seq(&mut idx.by_flag, Arc::as_ptr(&old_flag) as usize, popped_seq);
        }

        assert_eq!(queue.len(), 16);
        assert!(idx.by_flag.len() <= 16, "by_flag leaked: {}", idx.by_flag.len());
        let total_seqs: usize = idx.by_flag.values().map(VecDeque::len).sum();
        assert_eq!(total_seqs, 16);
    }

    #[test]
    fn cancel_index_prunes_by_budget_and_mixed_keys_bounded() {
        let mut idx = CancelIndex::default();
        let mut queue: VecDeque<Option<(u64, usize, usize)>> = VecDeque::new();
        let mut head_seq: u64 = 0;

        for i in 0..16usize {
            let seq = head_seq.wrapping_add(queue.len() as u64);
            let flag_key = 0x1000 + i * 8;
            let budget_key = 0x9000 + (i % 4) * 8;
            idx.by_flag.entry(flag_key).or_default().push_back(seq);
            idx.by_budget.entry(budget_key).or_default().push_back(seq);
            queue.push_back(Some((seq, flag_key, budget_key)));
        }

        for i in 0..50_000usize {
            let seq = head_seq.wrapping_add(queue.len() as u64);
            let flag_key = 0x2000 + i * 8;
            let budget_key = 0xA000 + i * 8;
            idx.by_flag.entry(flag_key).or_default().push_back(seq);
            idx.by_budget.entry(budget_key).or_default().push_back(seq);
            queue.push_back(Some((seq, flag_key, budget_key)));

            let popped_seq = head_seq;
            head_seq = head_seq.wrapping_add(1);
            let (_, old_flag, old_budget) = queue.pop_front().unwrap().unwrap();
            CancelIndex::remove_seq(&mut idx.by_flag, old_flag, popped_seq);
            CancelIndex::remove_seq(&mut idx.by_budget, old_budget, popped_seq);
        }

        assert!(idx.by_flag.len() <= 16, "by_flag leaked: {}", idx.by_flag.len());
        assert!(idx.by_budget.len() <= 16, "by_budget leaked: {}", idx.by_budget.len());
        assert_eq!(idx.by_budget.values().map(VecDeque::len).sum::<usize>(), 16);
    }

    #[test]
    fn cancel_index_real_queue_e2e_by_flag_and_budget() {
        let prog = celc_parser::parse("actor A{state{n:u64=0}Inc(x:u64):u64 -> state.n+=x,return state.n.}").unwrap();
        let p = Arc::new(Plan::compile(&prog, "A", 1).unwrap());
        let handler_id = p.contract().handlers[0].id;
        let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
        let mut actor = Actor::new(p, image, 8, owned_async::Options::default()).unwrap();

        // Enqueue 4 calls without stepping so all stay queued in actor's real mailbox & CancelIndex.
        let flag_a = Arc::new(AtomicBool::new(false));
        let budget_b = Arc::new(owned_async::SharedBudget::new(100_000));
        let flag_keep = Arc::new(AtomicBool::new(false));

        let rx_first = actor.try_call_with_options(handler_id, vec![Value::U64(1)], owned_async::Options::default()).unwrap();
        let rx_flag_a = actor
            .try_call_with_options(
                handler_id,
                vec![Value::U64(2)],
                owned_async::Options { cancel: Some(Arc::clone(&flag_a)), ..Default::default() },
            )
            .unwrap();
        let rx_budget_b = actor
            .try_call_with_options(
                handler_id,
                vec![Value::U64(3)],
                owned_async::Options { shared: Some(Arc::clone(&budget_b)), ..Default::default() },
            )
            .unwrap();
        let rx_keep = actor
            .try_call_with_options(
                handler_id,
                vec![Value::U64(4)],
                owned_async::Options { cancel: Some(Arc::clone(&flag_keep)), ..Default::default() },
            )
            .unwrap();

        assert_eq!(actor.live_queued, 4);

        // Cancel by flag_a -> only rx_flag_a gets Cancelled, index entry removed.
        actor.cancel_flag(&flag_a);
        assert!(matches!(rx_flag_a.try_recv(), Ok(Err(Fault::Cancelled))));
        assert_eq!(actor.live_queued, 3);
        assert!(rx_first.try_recv().is_err());
        assert!(rx_budget_b.try_recv().is_err());
        assert!(rx_keep.try_recv().is_err());

        // Cancel by budget_b -> only rx_budget_b gets Cancelled, index entry removed.
        actor.cancel_budget(&budget_b);
        assert!(matches!(rx_budget_b.try_recv(), Ok(Err(Fault::Cancelled))));
        assert_eq!(actor.live_queued, 2);
        assert!(rx_first.try_recv().is_err());
        assert!(rx_keep.try_recv().is_err());

        // Remaining index entries correspond only to flag_keep (1 entry).
        let idx = actor.cancel_index.as_ref().unwrap();
        assert_eq!(idx.by_flag.len(), 1);
        assert!(idx.by_budget.is_empty());
    }

}

#[cfg(all(test, feature = "actor-profile"))]
#[test]
fn scalar_leaf_prepare_reported_populates_request_timing() {
    let _guard = crate::perf::request::enable();
    let ast = celc_parser::parse(
        "actor Counter { state { n: u64 = 0 } Inc(v: u64): u64 -> state.n += v, return state.n . }",
    )
    .unwrap();
    let plan = Arc::new(Plan::compile(&ast, "Counter", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [1; 32], 1, ()));
    let mut actor = Actor::new(plan, image, 8, owned_async::Options::default()).unwrap();
    let inv = actor
        .try_call_reported(1, vec![Value::U64(5)], owned_async::Options::default())
        .unwrap();
    assert!(matches!(
        actor.poll(64),
        Poll::Finished {
            committed: true,
            ..
        }
    ));
    let snap = inv.report();
    assert!(
        snap.timing.is_some(),
        "scalar leaf fast path must preserve request timing under actor-profile"
    );
}
