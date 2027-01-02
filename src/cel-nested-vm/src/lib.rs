#![recursion_limit = "256"]
//! Resumable execution of verified recursive Typed MIR.
//! Cooperative Cranelift code runs over stackless frames with owned values.
//! Each yield retains block, operation cursor, Phi predecessor and registers.
//! CodeImage Arc stays pinned across scheduler work stealing and yields.
//! Source helpers use explicit frames; declared effects and NIFs call the host.
//! Actor state is committed when the owner receives a validated return value.
// Function signatures here mirror Typed MIR continuation-state shapes and
// GuestV1/GuestAsyncV1 parameter order. Grouping them into ad-hoc structs
// would decouple the interpreter from the ABI it has to reproduce, so the
// argument-count lint is allowed for this crate only.
#![allow(clippy::too_many_arguments)]
pub mod actor;
pub mod completion_slot;
pub use completion_slot::{OneShotSender, OneShotSlot, ReplySlot};
pub mod perf;
pub mod vm_actor_bridge;
pub mod vm_actor_cooperative;
pub mod vm_actor_upgrade_batch;
pub mod native;
pub mod checkpoint;
pub mod actor_checkpoint;
pub mod actor_inbox;
pub mod actor_snapshot;
pub mod actor_dedup;
mod timing_wheel;
pub mod wait_registry;
pub mod async_wake;
pub mod vm_async_service;
pub mod async_effect_executor;
pub mod retained_reply_queue;
/// Ordinary synchronous Typed MIR execution; independent of Actor admission.
pub mod eval;
pub mod nif;
mod cranelift_jit;
pub(crate) mod hw_limits;
pub(crate) mod resumable_jit;
mod jit_fuel;
mod resumable_values;
mod eval_bundles;
mod eval_flow;
mod eval_registers;
mod eval_scalars;
/// Serial async Shell submissions with independently retained typed bindings.
pub mod async_session;
pub mod shared_session;
mod state_migration;
pub mod guest_actor_migration;
pub mod owned_async;
pub mod call_stack;
pub use call_stack::{DynamicArgs, DynamicModule, DynamicReturnAdapter};
pub mod async_actor;
pub mod wait_timer;
pub mod scheduled_actor;
mod mpsc_inbox;
mod concurrent;
mod process_dict;
pub mod service_events;
pub mod std_io;
pub mod process;
pub mod local_actor;
pub mod fs_watch_core;
pub(crate) mod proc_h3_bridge;
pub(crate) mod proc_io_bridge;
pub mod proc_engine;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool,Ordering};
use std::sync::{Arc,Mutex,MutexGuard};
use cel_code_lifetime::CodeImage;
use cel_scheduler::{Runnable,SchedulerHandle};
use celc_mir::nested::{self,Binary,Function,Op,Reg,Signature,TextQuery,Unary};
use celc_mir::sum_layout::{SumVariant,Value,ValueShape};
/// Cold companion to `read_ref`. Keeping the message formatting out of the
/// dispatch path is what lets the hot accessor stay inlinable.
#[cold]
#[inline(never)]
fn unavailable_register(reg:Reg)->Fault{
 Fault::InvalidPlan(format!("SSA register {} unavailable",reg.0))
}

const MAX_QUANTUM:usize=16_384;
/// Largest cooperative slice budget accepted by the general scheduler clamp.
pub const MAX_SLICE_BUDGET:usize=MAX_QUANTUM;
/// Clamp a requested scheduler slice budget to `1..=MAX_SLICE_BUDGET` for the
/// `ScheduledActor` / Cranelift cooperative entry point. Direct `Frame::poll(0)`
/// still yields immediately (0 work), and native segments may apply a tighter
/// backend-specific `segment_fuel` cap.
pub fn slice_budget(requested:usize)->usize{requested.clamp(1,MAX_SLICE_BUDGET)}
/// Logical live register values only; operation scratch and allocator/RSS
/// are separate. Large individual operations still obey their own quotas.
/// Compute the logical register layout size for a resumable frame.
fn frame_budget(kinds:&[ValueShape])->Result<usize,Fault>{
 let mut bytes=0usize;
 for kind in kinds{
  let size=kind.layout().map_err(|e|Fault::InvalidPlan(e.0))?.size;
  bytes=bytes.checked_add(size).ok_or_else(||
   Fault::InvalidPlan("resumable frame size overflow".into())
  )?;
 }
 Ok(bytes)
}
fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|p|p.into_inner())
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Fault{
 InvalidPlan(String),InvalidValue(String),Arithmetic,WrongVariant,
 ExplicitTrap,Cancelled,DeadlineExceeded,AlreadyFinished,
 DepthExceeded,MemoryExceeded,
 OutputExceeded,
 Exception{class:String,reason:String},
}
impl Fault{
 pub fn normalize_uncaught_top_level(self)->Self{
  match self{
   Self::Exception{class,..} if class=="throw"=>Self::Exception{class:"error".into(),reason:"nocatch".into()},
   other=>other,
  }
 }
}
#[derive(Clone,Debug)]
pub(crate) struct MachineExcState{
 pub(crate) class:celc_mir::atom::AtomId,
 pub(crate) reason:celc_mir::atom::AtomId,
 pub(crate) trace:String,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Completed{
 pub reply:Option<Value>,
 /// Exact Actor state capture order from the verified Function MIR.
 pub state:Vec<Value>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Poll{Yielded,Complete(Completed),Failed(Fault)}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Cursor{
 pub block:usize,pub next_op:usize,
 pub entered:bool,pub predecessor:Option<usize>,
}
pub struct Machine{
 pub(crate) code:Arc<CodeImage>,
 pub(crate) function:Arc<Function>,
 pub(crate) registers:Vec<Option<Value>>,
 pub(crate) cursor:Cursor,
 pub(crate) terminal:bool,
 memory:Option<RegisterBudget>,
 calls:Option<call_stack::State>,
 jit:Option<Arc<resumable_jit::Cache>>,
 active_body:Option<(Arc<Function>,Arc<resumable_jit::Body>)>,
 pub(crate) vectors:Option<Arc<celc_mir::vector_liveness::VectorPlan>>,
 pub(crate) exc:Option<Box<MachineExcState>>,
}
struct RegisterBudget{costs:Vec<usize>,live:usize,views:Option<resumable_jit::ViewCache>}
impl Machine {
 pub(crate) fn sync_scalar_budget(&mut self, costs: impl ExactSizeIterator<Item = usize>) {
  let len = costs.len();
  match &mut self.memory {
   Some(budget) if budget.costs.len() == len => {
    let mut live = 0usize;
    for (dst, c) in budget.costs.iter_mut().zip(costs) {
     *dst = c;
     live = live.saturating_add(c);
    }
    budget.live = live;
    budget.views = None;
   }
   slot => {
    let mut vec = Vec::with_capacity(len);
    let mut live = 0usize;
    for c in costs {
     vec.push(c);
     live = live.saturating_add(c);
    }
    *slot = Some(RegisterBudget { costs: vec, live, views: None });
   }
  }
 }

 pub(crate) fn scalar_budget_costs(&self) -> Option<&[usize]> {
  self.memory.as_ref().map(|b| b.costs.as_slice())
 }
}

impl RegisterBudget{
 #[inline]
 fn replace_cost(&mut self,r:Reg,cost:usize,caller_bytes:usize)->Result<(),Fault>{
  let previous=self.costs.get_mut(r.0).ok_or_else(||Fault::InvalidPlan("missing register budget".into()))?;
  let live=self.live.checked_sub(*previous).and_then(|n|n.checked_add(cost))
   .filter(|n|n.checked_add(caller_bytes).is_some())
   .ok_or_else(||Fault::InvalidValue("managed frame exceeds logical value budget".into()))?;
  self.live=live;*previous=cost;Ok(())
 }
}
#[derive(Default)]
struct RegisterBuffers{registers:Vec<Option<Value>>,costs:Vec<usize>}
const REGISTER_POOL_BYTES:usize=2*1024*1024;
const REGISTER_POOL_MAX:usize=256;
const REGISTER_POOL_ITEM_BYTES:usize=64*1024;
thread_local!{
 static REGISTER_POOL:std::cell::RefCell<Vec<RegisterBuffers>>=const{std::cell::RefCell::new(Vec::new())};
}
impl RegisterBuffers{
 fn retained_bytes(&self)->usize{
  self.registers.capacity().saturating_mul(std::mem::size_of::<Option<Value>>())
   .saturating_add(self.costs.capacity().saturating_mul(std::mem::size_of::<usize>()))
 }
 // Prefer a fitting buffer, but retain no execution data, code pins or
 // validated layout. Slots and costs are initialized for every new frame.
 fn acquire(self,slots:usize)->Self{
  if self.retained_bytes()!=0||slots==0{return self;}
  REGISTER_POOL.try_with(|pool|{
   let mut pool=pool.borrow_mut();
   let i=pool.iter().enumerate().filter(|(_,b)|
    b.registers.capacity()>=slots&&b.costs.capacity()>=slots)
    .min_by_key(|(_,b)|b.retained_bytes()).map(|(i,_)|i)?;
   Some(pool.swap_remove(i))
  }).ok().flatten().unwrap_or(self)
 }
 pub(crate) fn recycle(mut self){
  // Clear values iteratively before touching TLS so 200K-deep structures never overflow C-stack.
  for v in self.registers.drain(..).flatten() {
   celc_mir::sum_layout::drop_value_iterative(v);
  }
  self.costs.clear();
  let size=self.retained_bytes();
  if size==0||size>REGISTER_POOL_ITEM_BYTES{return;}
  let _=REGISTER_POOL.try_with(|pool|{
   let mut pool=pool.borrow_mut();
   if pool.len()<REGISTER_POOL_MAX&&
    pool.iter().map(Self::retained_bytes).sum::<usize>()+size<=REGISTER_POOL_BYTES{
    pool.push(self);
   }
  });
 }
}
#[cfg(test)]
#[test]
fn worker_register_pool_reuses_only_empty_bounded_buffers(){
 REGISTER_POOL.with(|pool|pool.borrow_mut().clear());
 let original=RegisterBuffers{registers:Vec::with_capacity(32),costs:Vec::with_capacity(32)};
 let pointer=original.registers.as_ptr();
 original.recycle();
 let mut reuse=RegisterBuffers::default().acquire(16);
 assert_eq!(reuse.registers.as_ptr(),pointer);
 assert!(reuse.registers.is_empty()&&reuse.costs.is_empty());
 reuse.registers.push(Some(Value::U64(42)));
 reuse.costs.push(9);
 reuse.recycle();
 let reuse=RegisterBuffers::default().acquire(32);
 assert_eq!(reuse.registers.as_ptr(),pointer);
 assert!(reuse.registers.is_empty()&&reuse.costs.is_empty());
 reuse.recycle();
 for _ in 0..(REGISTER_POOL_MAX+8){RegisterBuffers{registers:Vec::with_capacity(64),costs:Vec::with_capacity(64)}.recycle();}
 REGISTER_POOL.with(|pool|{
  let pool=pool.borrow();
  assert!(pool.len()<=REGISTER_POOL_MAX);
  assert!(pool.iter().map(RegisterBuffers::retained_bytes).sum::<usize>()<=REGISTER_POOL_BYTES);
 });
 REGISTER_POOL.with(|pool|pool.borrow_mut().clear());
}
impl Machine{
 pub fn new(
  code:Arc<CodeImage>,function:Arc<Function>,
  signatures:&HashMap<String,Signature>,parameters:&[Value]
 )->Result<Self,Fault>{
  Self::frame(code,function,signatures,parameters,true,false)
 }
 fn frame(
  code:Arc<CodeImage>,function:Arc<Function>,
  signatures:&HashMap<String,Signature>,parameters:&[Value],actor:bool,allow_calls:bool
 )->Result<Self,Fault>{
  Self::frame_owned(code,function,signatures,parameters.to_vec(),actor,allow_calls)
 }
 pub(crate) fn frame_owned(
  code:Arc<CodeImage>,function:Arc<Function>,
  signatures:&HashMap<String,Signature>,parameters:Vec<Value>,actor:bool,allow_calls:bool
 )->Result<Self,Fault>{
  Self::frame_owned_reusing(code,function,signatures,parameters,actor,allow_calls,false,RegisterBuffers::default())
 }
 pub(crate) fn frame_owned_reusing(
  code:Arc<CodeImage>,function:Arc<Function>,
  signatures:&HashMap<String,Signature>,parameters:Vec<Value>,actor:bool,allow_calls:bool,
  verified:bool,buffers:RegisterBuffers
 )->Result<Self,Fault>{
  // Call programs were verified as a closed immutable set at admission.
  // Rechecking a whole function on every recursive call would consume an
  // unmetered amount of work inside one scheduler instruction.
  if !allow_calls{nested::verify(&function,signatures)
   .map_err(|e|Fault::InvalidPlan(e.0))?;}
  if function.recoverable!=actor||!actor&&!function.captures.is_empty(){
   return Err(Fault::InvalidPlan("MIR function does not match its Actor/ordinary frame profile".into()));
  }
  if parameters.len()!=function.parameters.len(){
   return Err(Fault::InvalidValue("Actor parameter count mismatch".into()));
  }
  if !allow_calls{frame_budget(&function.kinds)?;}
  for block in &function.blocks{
   if !allow_calls&&block.operations.iter().any(|op|match op{
    Op::Call{name,..}|Op::CallUnit{name,..}=>nested::exc_intrinsic_signature(name).is_none(),
    _=>false,
   }){
    return Err(Fault::InvalidPlan(
     "effectful/native helper calls require resumable call frames".into()
    ));
   }
  }
  let (registers,memory)=Self::argument_registers(&function,parameters.into_iter().map(Ok),verified,buffers)?;
  Ok(Self{code,function,registers,
   cursor:Cursor{block:0,next_op:0,entered:false,predecessor:None},
   terminal:false,memory:Some(memory),calls:None,vectors:None,jit:None,active_body:None,exc:None})
 }
 fn argument_registers(function:&Function,arguments:impl Iterator<Item=Result<Value,Fault>>,verified:bool,buffers:RegisterBuffers)
  ->Result<(Vec<Option<Value>>,RegisterBudget),Fault>{
  let RegisterBuffers{mut registers,mut costs}=buffers.acquire(function.kinds.len());
  registers.clear();
  registers.resize_with(function.kinds.len(),||None);
  costs.clear();
  costs.resize(function.kinds.len(),0);
  let mut memory=RegisterBudget{costs,live:0,views:None};
  for ((&r,argument),shape) in function.parameters.iter().zip(arguments).zip(&function.signature.parameters){
   let value=argument?;
   if !verified{shape.validate_value(&value).map_err(|e|Fault::InvalidValue(e.0))?;}
   let cost=eval::typed_logical_bytes(&value,shape)?;
   memory.live=memory.live.checked_add(cost)
    .ok_or_else(||Fault::InvalidValue("managed frame logical value size overflow".into()))?;
   memory.costs[r.0]=cost;
   registers[r.0]=Some(value);
  }
  Ok((registers,memory))
 }
 fn argument_registers_with_costs(function:&Function,arguments:impl Iterator<Item=Result<(Value,usize),Fault>>,buffers:RegisterBuffers)
  ->Result<(Vec<Option<Value>>,RegisterBudget),Fault>{
  let RegisterBuffers{mut registers,mut costs}=buffers.acquire(function.kinds.len());
  registers.clear();
  registers.resize_with(function.kinds.len(),||None);
  costs.clear();
  costs.resize(function.kinds.len(),0);
  let mut memory=RegisterBudget{costs,live:0,views:None};
  for (&r,argument) in function.parameters.iter().zip(arguments){
   let (value,cost)=argument?;
   memory.live=memory.live.checked_add(cost)
    .ok_or_else(||Fault::InvalidValue("managed frame logical value size overflow".into()))?;
   memory.costs[r.0]=cost;
   registers[r.0]=Some(value);
  }
  Ok((registers,memory))
 }
 pub fn cursor(&self)->Cursor{self.cursor}
 pub fn code_version(&self)->u64{self.code.version}
 pub fn code_image(&self)->Arc<CodeImage>{Arc::clone(&self.code)}
 pub fn is_finished(&self)->bool{self.terminal}
 /// Release retained values at a terminal boundary without releasing the
 /// CodeImage pin before the task owner has consumed its terminal result.
 pub(crate) fn clear_values(&mut self){
  for v in self.registers.drain(..).flatten() {
   celc_mir::sum_layout::drop_value_iterative(v);
  }
  if let Some(calls)=&mut self.calls{calls.clear();}
  if let Some(memory)=&mut self.memory{memory.costs.clear();memory.live=0;memory.views=None;}
  self.exc=None;
 }
 /// Clear live values and extract backing register/cost buffers for reuse by
 /// the next segment or Actor turn without reallocating `Vec`s.
 pub(crate) fn take_buffers(&mut self)->RegisterBuffers{
  let mut registers=std::mem::take(&mut self.registers);
  for v in registers.drain(..).flatten() {
   celc_mir::sum_layout::drop_value_iterative(v);
  }
  let mut costs=if let Some(memory)=&mut self.memory{
   memory.live=0;memory.views=None;
   std::mem::take(&mut memory.costs)
  }else{Vec::new()};
  costs.clear();
  if let Some(calls)=&mut self.calls{calls.clear();}
  self.exc=None;
  RegisterBuffers{registers,costs}
 }
 /// Reset a single-segment Machine in-place for the next fire-and-forget turn
 /// without reallocating `registers`, `costs`, or `active_body`.
 pub(crate) fn reset_single_segment(&mut self,state:&[Value],args:&[Value])->Result<usize,Fault>{
  if state.len()+args.len()!=self.function.parameters.len(){
   return Err(Fault::InvalidValue("Actor parameter count mismatch".into()));
  }
  for slot in &mut self.registers{*slot=None;}
  let mut live=0usize;
  let mut idx=0usize;
  if let Some(memory)=&mut self.memory{
   memory.costs.fill(0);
   memory.views=None;
   for value in state{
    let r=self.function.parameters[idx];idx+=1;
    let cost=eval::typed_logical_bytes(value,&self.function.kinds[r.0])?;
    live=live.checked_add(cost)
     .ok_or_else(||Fault::InvalidValue("managed frame logical value size overflow".into()))?;
    memory.costs[r.0]=cost;
    self.registers[r.0]=Some(value.clone());
   }
   for value in args{
    let r=self.function.parameters[idx];idx+=1;
    let cost=eval::typed_logical_bytes(value,&self.function.kinds[r.0])?;
    live=live.checked_add(cost)
     .ok_or_else(||Fault::InvalidValue("managed frame logical value size overflow".into()))?;
    memory.costs[r.0]=cost;
    self.registers[r.0]=Some(value.clone());
   }
   memory.live=live;
  }else{
   for value in state{let r=self.function.parameters[idx];idx+=1;self.registers[r.0]=Some(value.clone());}
   for value in args{let r=self.function.parameters[idx];idx+=1;self.registers[r.0]=Some(value.clone());}
  }
  self.cursor=Cursor{block:0,next_op:0,entered:false,predecessor:None};
  self.terminal=false;
  self.exc=None;
  Ok(live)
 }
 /// Zero-clone variant of `reset_single_segment`: validates parameter counts,
 /// logical byte sizes, and memory budget before moving owned `DirectArgs`
 /// directly into the parameter registers.
 pub(crate) fn reset_single_segment_owned(
  &mut self,
  state:&[Value],
  args:owned_async::DirectArgs,
  max_memory_bytes:usize,
  storage:usize,
 )->Result<(usize,usize),(owned_async::Error,owned_async::DirectArgs)>{
  if state.len()+args.len()!=self.function.parameters.len(){
   return Err((owned_async::Error::Machine(Fault::InvalidValue("Actor parameter count mismatch".into())),args));
  }
  let mut live=0usize;
  let mut state_costs=[0usize;16];
  let mut arg_costs=[0usize;8];
  let use_inline_costs=state.len()<=state_costs.len()&&args.len()<=arg_costs.len();
  let mut heap_costs=Vec::new();
  if self.memory.is_some(){
   if !use_inline_costs{heap_costs.reserve(state.len()+args.len());}
   let mut idx=0usize;
   for (i,value) in state.iter().enumerate(){
    let r=self.function.parameters[idx];idx+=1;
    let cost=match eval::typed_logical_bytes(value,&self.function.kinds[r.0]){
     Ok(c)=>c,
     Err(f)=>return Err((owned_async::Error::Machine(f),args)),
    };
    let Some(next)=live.checked_add(cost) else{
     return Err((owned_async::Error::Machine(Fault::InvalidValue("managed frame logical value size overflow".into())),args));
    };
    live=next;
    if use_inline_costs{state_costs[i]=cost;}else{heap_costs.push(cost);}
   }
   for (i,value) in args.as_slice().iter().enumerate(){
    let r=self.function.parameters[idx];idx+=1;
    let cost=match eval::typed_logical_bytes(value,&self.function.kinds[r.0]){
     Ok(c)=>c,
     Err(f)=>return Err((owned_async::Error::Machine(f),args)),
    };
    let Some(next)=live.checked_add(cost) else{
     return Err((owned_async::Error::Machine(Fault::InvalidValue("managed frame logical value size overflow".into())),args));
    };
    live=next;
    if use_inline_costs{arg_costs[i]=cost;}else{heap_costs.push(cost);}
   }
  }
  let initial=live.saturating_mul(2).saturating_add(storage);
  if initial>max_memory_bytes{
   return Err((owned_async::Error::MemoryExceeded,args));
  }
  for slot in &mut self.registers{*slot=None;}
  let mut idx=0usize;
  if let Some(memory)=&mut self.memory{
   memory.costs.fill(0);
   memory.views=None;
   for (i,value) in state.iter().enumerate(){
    let r=self.function.parameters[idx];idx+=1;
    memory.costs[r.0]=if use_inline_costs{state_costs[i]}else{heap_costs[i]};
    self.registers[r.0]=Some(value.clone());
   }
   let arg_base=state.len();
   match args{
    owned_async::DirectArgs::Empty=>{}
    owned_async::DirectArgs::One(value)=>{
     let r=self.function.parameters[idx];
     memory.costs[r.0]=if use_inline_costs{arg_costs[0]}else{heap_costs[arg_base]};
     self.registers[r.0]=Some(value);
    }
    owned_async::DirectArgs::Many(values)=>{
     for (i,value) in values.into_iter().enumerate(){
      let r=self.function.parameters[idx];idx+=1;
      memory.costs[r.0]=if use_inline_costs{arg_costs[i]}else{heap_costs[arg_base+i]};
      self.registers[r.0]=Some(value);
     }
    }
   }
   memory.live=live;
  }else{
   for value in state{let r=self.function.parameters[idx];idx+=1;self.registers[r.0]=Some(value.clone());}
   match args{
    owned_async::DirectArgs::Empty=>{}
    owned_async::DirectArgs::One(value)=>{
     let r=self.function.parameters[idx];
     self.registers[r.0]=Some(value);
    }
    owned_async::DirectArgs::Many(values)=>{
     for value in values{let r=self.function.parameters[idx];idx+=1;self.registers[r.0]=Some(value);}
    }
   }
  }
  self.cursor=Cursor{block:0,next_op:0,entered:false,predecessor:None};
  self.terminal=false;
  self.exc=None;
  Ok((live,initial))
 }
 pub(crate) fn rebudget(&mut self)->Result<(),Fault>{
  if self.memory.is_none(){return Ok(());}
  let mut costs=Vec::with_capacity(self.registers.len());let mut live=0usize;
  for value in &self.registers{
   let cost=value.as_ref().map(eval::logical_value_bytes).transpose()?.unwrap_or(0);
   live=live.checked_add(cost)
    .ok_or_else(||Fault::InvalidValue("managed frame logical value size overflow".into()))?;
   costs.push(cost);
  }
  self.memory=Some(RegisterBudget{costs,live,views:None});Ok(())
 }
 fn kind(&self,r:Reg)->Result<&ValueShape,Fault>{
  self.function.kinds.get(r.0)
   .ok_or_else(||Fault::InvalidPlan("unknown typed register".into()))
 }
 fn read_ref(&self,r:Reg)->Result<&Value,Fault>{
  self.registers.get(r.0).and_then(|v|v.as_ref()).ok_or_else(||unavailable_register(r))
 }
 fn read(&self,r:Reg)->Result<Value,Fault>{self.read_ref(r).cloned()}
 /// A moved scalar sequence needs no copy or retained-value drop when its
 /// previous destination is empty.
 fn can_replace_scalar_index(&self,source:Reg,dest:Reg)->bool{
  source==dest||self.registers[dest.0].is_none()
 }
 /// An ordinary return retires this register frame. Transfer its value rather
 /// than copying an aggregate that would immediately be dropped with it.
 fn take_return(&mut self,r:Reg)->Result<Value,Fault>{
  let value=self.registers.get_mut(r.0).and_then(Option::take)
   .ok_or_else(||Fault::InvalidPlan(format!("SSA register {} unavailable",r.0)))?;
  if !is_scalar_value(&value){
   if let Some(cache)=self.memory.as_mut().and_then(|m|m.views.as_mut()){cache.invalidate(r);}
  }
  if let Some(memory)=&mut self.memory{
   let cost=memory.costs.get_mut(r.0).ok_or_else(||Fault::InvalidPlan("missing register budget".into()))?;
   memory.live=memory.live.checked_sub(*cost).ok_or(Fault::MemoryExceeded)?;*cost=0;
  }
  Ok(value)
 }
 /// Move one field out of a struct register when a subsequent `WithField` in
 /// the same block overwrites the same field index with no intervening reads.
 pub(crate) fn steal_field(&mut self,source:Reg,index:usize)->Result<Value,Fault>{
  let slot=self.registers.get_mut(source.0).and_then(Option::as_mut)
   .ok_or_else(||unavailable_register(source))?;
  let Value::Record(values)=slot else{
   return Err(Fault::InvalidPlan("field read requires a struct".into()));
  };
  let field=values.get_mut(index)
   .ok_or_else(||Fault::InvalidPlan("struct field index out of bounds".into()))?;
  let stolen=std::mem::replace(field,Value::None);
  if !is_scalar_value(&stolen){
   if let Some(cache)=self.memory.as_mut().and_then(|m|m.views.as_mut()){cache.invalidate(source);}
   if let Some(memory)=&mut self.memory{
    let stolen_bytes=match self.function.kinds.get(source.0){
     Some(ValueShape::Struct{fields,..})=>fields.get(index)
      .and_then(|(_,shape)|eval::typed_logical_bytes(&stolen,shape).ok())
      .unwrap_or_else(||eval::logical_value_bytes(&stolen).unwrap_or(0)),
     _=>eval::logical_value_bytes(&stolen).unwrap_or(0),
    };
    let delta=stolen_bytes.saturating_sub(std::mem::size_of::<Value>());
    if let Some(cost)=memory.costs.get_mut(source.0){
     let sub=delta.min(*cost);
     *cost-=sub;
     memory.live=memory.live.saturating_sub(sub);
    }
   }
  }
  Ok(stolen)
 }
 /// Copy an operand, or transfer it when the ownership plan proved this is
 /// its last use. A transferred register is unavailable afterwards.
 fn operand(&mut self,r:Reg,moved:bool)->Result<Value,Fault>{
  if moved{self.take_return(r)}else{self.read(r)}
 }
 fn push_binary(&mut self,dest:Reg,source:Reg,value:Reg,moved:bool)->Result<(),Fault>{
  let byte=u8::try_from(self.sequence_index(value)?)
   .map_err(|_|Fault::InvalidValue("binary byte must be in 0..255".into()))?;
  let Value::Bytes(mut bytes)=self.operand(source,moved)? else{
   return Err(Fault::InvalidPlan("binary append requires Binary".into()));
  };
  if bytes.len()>=celc_mir::sum_layout::max_heap_bytes(){
   return Err(Fault::InvalidValue("Binary exceeds its allocation quota".into()));
  }
  bytes.push(byte);self.write(dest,Value::Bytes(bytes))
 }
 fn write(&mut self,r:Reg,value:Value)->Result<(),Fault>{
  self.kind(r)?.validate_verified_value(&value).map_err(|e|Fault::InvalidValue(e.0))?;
  self.store(r,value)
 }
 /// Write the result of a verified update/constructor whose children are
 /// already typed register values; only the container itself is checked.
 fn write_built(&mut self,r:Reg,value:Value)->Result<(),Fault>{
  self.kind(r)?.validate_built_value(&value).map_err(|e|Fault::InvalidValue(e.0))?;
  self.store(r,value)
 }
 fn write_built_with_cost(&mut self,r:Reg,value:Value,known_cost:Option<usize>)->Result<(),Fault>{
  self.kind(r)?.validate_built_value(&value).map_err(|e|Fault::InvalidValue(e.0))?;
  self.store_with_cost(r,value,known_cost)
 }
 fn store(&mut self,r:Reg,value:Value)->Result<(),Fault>{
  self.store_with_cost(r,value,None)
 }
 fn store_ok(&mut self,r:Reg,inner:Value)->Result<(),Fault>{
  if self.memory.is_none(){
   let dest=self.registers.get_mut(r.0)
    .ok_or_else(||Fault::InvalidPlan("SSA destination out of bounds".into()))?;
   if let Some(Value::Ok(existing))=dest.as_mut(){
    **existing=inner;
    return Ok(());
   }
   *dest=Some(Value::Ok(box_value(inner)));
   return Ok(());
  }
  self.store(r,Value::Ok(box_value(inner)))
 }
 fn store_with_cost(&mut self,r:Reg,value:Value,known_cost:Option<usize>)->Result<(),Fault>{
  if let Some(memory)=&mut self.memory{
   let shape=self.function.kinds.get(r.0).ok_or_else(||Fault::InvalidPlan("unknown typed register".into()))?;
   let cost=match known_cost{Some(bytes)=>bytes,None=>eval::typed_logical_bytes(&value,shape)?};
   memory.replace_cost(r,cost,self.calls.as_ref().map_or(0,|calls|calls.bytes()))?;
  }
  let dest=self.registers.get_mut(r.0)
   .ok_or_else(||Fault::InvalidPlan("SSA destination out of bounds".into()))?;
  if !is_scalar_value(&value)||dest.as_ref().is_some_and(|old|!is_scalar_value(old)){
   if let Some(cache)=self.memory.as_mut().and_then(|m|m.views.as_mut()){cache.invalidate(r);}
  }
  *dest=Some(value);
  Ok(())
 }
}
fn is_scalar_value(value:&Value)->bool{
 matches!(value,Value::I64(_)|Value::U64(_)|Value::Bool(_)|Value::Char(_)|Value::Float(_))
}
impl Machine{
 /// Simultaneously transfer all incoming Phi values before overwriting
 /// a single target. A loop backedge can read the previous Phi value.
 fn enter(&mut self)->Result<(),Fault>{
  if let Some(vectors)=self.vectors.as_ref().cloned(){
   if let Some(edge)=self.cursor.predecessor.and_then(|from|vectors.phi_edge(self.cursor.block,from)){
    return self.enter_phi_edge(edge);
   }
  }
  let block=self.function.blocks.get(self.cursor.block)
   .ok_or_else(||Fault::InvalidPlan("resume block out of range".into()))?;
  let count=block.operations.iter().take_while(|op|matches!(op,Op::Phi{..})).count();
  if count==0{self.cursor.next_op=0;self.cursor.entered=true;return Ok(());}
  if count<=4{
   // Common loop/branch merges need only a few parallel transfers. Stage
   // every source before writing any destination, without a heap allocation.
   let mut staged:[Option<(Reg,Value)>;4]=[const{None};4];
   for (slot,op) in staged.iter_mut().zip(block.operations.iter().take(count)){
    let Op::Phi{dest,sources}=op else{unreachable!()};
    let predecessor=self.cursor.predecessor.ok_or_else(||Fault::InvalidPlan("Phi has no predecessor".into()))?;
    let (_,source)=sources.iter().find(|(p,_)|p.0==predecessor).ok_or_else(||Fault::InvalidPlan("missing Phi predecessor".into()))?;
    *slot=Some((*dest,self.read(*source)?));
   }
   for (dest,value) in staged.into_iter().flatten(){self.write(dest,value)?;}
   self.cursor.next_op=count;self.cursor.entered=true;return Ok(());
  }
  let mut writes=Vec::new();
  for op in &block.operations{
   let Op::Phi{dest,sources}=op else{break};
   let predecessor=self.cursor.predecessor.ok_or_else(||
    Fault::InvalidPlan("Phi has no predecessor".into())
   )?;
   let (_,source)=sources.iter().find(|(p,_)|p.0==predecessor)
    .ok_or_else(||Fault::InvalidPlan("missing Phi predecessor".into()))?;
   writes.push((*dest,self.read(*source)?));
  }
  let count=writes.len();
  for (dest,value) in writes{self.write(dest,value)?;}
  self.cursor.next_op=count;
  self.cursor.entered=true;
  Ok(())
 }
 fn move_phi(&mut self,source:Reg,dest:Reg)->Result<(),Fault>{
  let value=self.registers[source.0].take().ok_or_else(||unavailable_register(source))?;
  if let Some(memory)=&mut self.memory{
   let cost=std::mem::take(&mut memory.costs[source.0]);
   memory.live-=std::mem::replace(&mut memory.costs[dest.0],cost);
   if let Some(cache)=&mut memory.views{
    let proof=cache.proof(source);
    cache.invalidate(source);cache.invalidate(dest);cache.restore_proof(dest,proof);
   }
  }
  self.registers[dest.0]=Some(value);Ok(())
 }
 fn enter_phi_edge(&mut self,edge:&celc_mir::vector_liveness::PhiEdge)->Result<(),Fault>{
  let count=edge.assignments.len();
  if !edge.requires_staging{
   for phi in &edge.assignments{
    if phi.source==phi.dest{continue;}
    // Both SSA registers have the same verified shape. A moved allocation
    // keeps its exact cost, including spare backing capacity.
    match phi.transfer{
     celc_mir::vector_liveness::Transfer::Move=>self.move_phi(phi.source,phi.dest)?,
     celc_mir::vector_liveness::Transfer::Copy=>self.store(phi.dest,self.read(phi.source)?)?,
    }
   }
  }else{
   let mut staged=Vec::with_capacity(count);
   for phi in &edge.assignments{
    if phi.source==phi.dest{continue;}
    let (value,proof)=match phi.transfer{
     celc_mir::vector_liveness::Transfer::Move=>{
      let proof=self.memory.as_ref().and_then(|m|m.views.as_ref()).and_then(|cache|cache.proof(phi.source));
      (self.take_return(phi.source)?,proof)
     }
     celc_mir::vector_liveness::Transfer::Copy=>(self.read(phi.source)?,None),
    };
    staged.push((phi.dest,value,proof));
   }
   for(dest,value,proof)in staged{
    self.store(dest,value)?;
    if let Some(cache)=self.memory.as_mut().and_then(|m|m.views.as_mut()){cache.restore_proof(dest,proof);}
   }
  }
  self.cursor.next_op=count;
  self.cursor.entered=true;
  Ok(())
 }
 fn variant(&self,source:Reg,which:SumVariant)->Result<(bool,Option<&Value>),Fault>{
  self.kind(source)?.tag_of(which)
   .map_err(|e|Fault::InvalidPlan(e.0))?;
  let (actual,payload)=Self::sum_parts(self.read_ref(source)?).ok_or_else(||Fault::InvalidValue("non-sum tag operand".into()))?;
  Ok((actual==which,payload))
 }
 fn sum_parts(value:&Value)->Option<(SumVariant,Option<&Value>)>{
  Some(match value{
   Value::None=>(SumVariant::None,None),
   Value::Some(v)=>(SumVariant::Some,Some(v.as_ref())),
   Value::Ok(v)=>(SumVariant::Ok,Some(v.as_ref())),
   Value::Err(v)=>(SumVariant::Err,Some(v.as_ref())),
   Value::Variant{tag,payload}=>(SumVariant::Named(*tag),payload.as_deref()),
   _=>return None,
  })
 }
 pub(crate) fn record_return(&mut self,dest:Reg,fields:&[Reg])->Result<(),Fault>{
  for r in fields{self.read_ref(*r)?;}
  let mut values=Vec::with_capacity(fields.len());
  for (i,&r) in fields.iter().enumerate(){
   let value=if fields[i+1..].contains(&r){self.read(r)?}else{self.take_return(r)?};
   values.push(value);
  }
  self.write_built(dest,Value::Record(values))
 }
 fn text(&self,source:Reg)->Result<&str,Fault>{
  match self.read_ref(source)?{
   Value::Text(text)=>Ok(text),
   _=>Err(Fault::InvalidPlan("String operation requires String operands".into())),
  }
 }
 fn vector(&mut self,source:Reg,moved:bool)->Result<(celc_mir::sum_layout::SharedVec,usize),Fault>{
  match self.operand(source,moved)?{
   Value::Vector{elements,capacity}=>Ok((elements,capacity)),
   _=>Err(Fault::InvalidPlan("operation requires Vec".into())),
  }
 }
 fn push_vector(&mut self,dest:Reg,source:Reg,value:Reg,moved:bool)->Result<(),Fault>{
  // A moved vector retains all old allocations. Cloning can shrink spare
  // capacity at any nesting level, so only reuse the cost on ownership transfer.
  let move_val=self.vectors.as_ref()
   .is_some_and(|v|(v.call_move_mask(self.cursor.block,self.cursor.next_op)&1)!=0);
  let previous=if moved&&self.memory.is_some(){Some(self.register_bytes(source)?)}else{None};
  let moved_val_bytes=if move_val&&previous.is_some(){Some(self.register_bytes(value)?)}else{None};
  let (mut elements,capacity)=self.vector(source,moved)?;
  let old_slots=capacity.max(elements.capacity());
  let capacity=self.grown_capacity(source,capacity,elements.len()+1)?;
  let item=if move_val{self.take_return(value)?}else{self.read(value)?};
  let child=if let Some(val_bytes)=moved_val_bytes{
   val_bytes-std::mem::size_of::<Value>()
  }else if previous.is_some()&&!is_scalar_value(&item){
   eval::typed_logical_bytes(&item,self.kind(value)?)?-std::mem::size_of::<Value>()
  }else{0};
  elements.push(item);
  let cost=previous.map(|bytes|{
   let slots=capacity.max(elements.capacity())-old_slots;
   slots.checked_mul(std::mem::size_of::<Value>()).and_then(|growth|bytes.checked_add(growth))
    .and_then(|n|n.checked_add(child)).ok_or(Fault::MemoryExceeded)
  }).transpose()?;
  let result=Value::Vector{elements,capacity};
  self.kind(dest)?.validate_built_value(&result).map_err(|e|Fault::InvalidValue(e.0))?;
  self.store_with_cost(dest,result,cost)
 }
 fn put_map(&mut self,dest:Reg,source:Reg,key_reg:Reg,val_reg:Reg,moved:bool)->Result<(),Fault>{
  let mask=self.vectors.as_ref()
   .map_or(0u64,|v|v.call_move_mask(self.cursor.block,self.cursor.next_op));
  let move_key=(mask&1)!=0;
  let move_val=(mask&2)!=0;
  let metered=self.memory.is_some();
  let previous=if moved&&metered{Some(self.register_bytes(source)?)}else{None};
  let moved_key_bytes=if move_key&&previous.is_some(){Some(self.register_bytes(key_reg)?)}else{None};
  let moved_val_bytes=if move_val&&previous.is_some(){Some(self.register_bytes(val_reg)?)}else{None};
  let key=if move_key{self.take_return(key_reg)?}else{self.read(key_reg)?};
  let value=if move_val{self.take_return(val_reg)?}else{self.read(val_reg)?};
  let Value::Map(mut entries)=self.operand(source,moved)? else{
   return Err(Fault::InvalidPlan("map update requires Map".into()));
  };
  let was_unique=previous.is_some()&&entries.is_unique();
  let old_storage=if was_unique{entries.storage_bytes()}else{0};
  let slot=std::mem::size_of::<Value>();
  let key_extra=if was_unique{
   if let Some(b)=moved_key_bytes{b-slot}
   else if is_scalar_value(&key){0}
   else{eval::typed_logical_bytes(&key,self.kind(key_reg)?)?-slot}
  }else{0};
  let val_extra=if was_unique{
   if let Some(b)=moved_val_bytes{b-slot}
   else if is_scalar_value(&value){0}
   else{eval::typed_logical_bytes(&value,self.kind(val_reg)?)?-slot}
  }else{0};
  let replaced=entries.put_returning_old(key,value);
  let cost=if let (Some(prev),true)=(previous,was_unique){
   let new_storage=entries.storage_bytes();
   let base=prev.checked_sub(old_storage).and_then(|n|n.checked_add(new_storage)).ok_or(Fault::MemoryExceeded)?;
   if let Some(old_val)=replaced{
    let old_extra=if is_scalar_value(&old_val){0}else{eval::typed_logical_bytes(&old_val,self.kind(val_reg)?)?-slot};
    Some(base.checked_sub(old_extra).and_then(|n|n.checked_add(val_extra)).ok_or(Fault::MemoryExceeded)?)
   }else{
    Some(base.checked_add(key_extra).and_then(|n|n.checked_add(val_extra)).ok_or(Fault::MemoryExceeded)?)
   }
  }else{None};
  self.write_built_with_cost(dest,Value::Map(entries),cost)
 }
 fn grown_capacity(&self,source:Reg,capacity:usize,needed:usize)->Result<usize,Fault>{
  let maximum=self.kind(source)?.sequence_capacity_verified().map_err(|e|Fault::InvalidPlan(e.0))?;
  if needed>maximum{return Err(Fault::InvalidValue("Vec capacity exceeds its allocation quota".into()));}
  Ok(if needed<=capacity{capacity}else{capacity.saturating_mul(2).max(4).max(needed).min(maximum)})
 }
 fn sequence_index(&self,index:Reg)->Result<usize,Fault>{
  match self.read(index)?{
   Value::I64(n)=>usize::try_from(n).map_err(|_|Fault::InvalidValue("sequence index must be nonnegative".into())),
   Value::U64(n)=>usize::try_from(n).map_err(|_|Fault::InvalidValue("sequence index exceeds address space".into())),
   _=>Err(Fault::InvalidPlan("sequence index requires an integer".into())),
  }
 }
 fn jump(&mut self,to:usize)->Result<(),Fault>{
  if to>=self.function.blocks.len(){
   return Err(Fault::InvalidPlan("successor out of bounds".into()));
  }
  self.cursor.predecessor=Some(self.cursor.block);
  self.cursor.block=to;
  self.cursor.next_op=0;
  self.cursor.entered=false;
  Ok(())
 }
 fn capture_return(&self,reply:Option<Reg>,values:&[Reg])->Result<Completed,Fault>{
    let reply=reply.map(|r|self.read(r)).transpose()?;
    let state=values.iter().map(|r|self.read(*r))
     .collect::<Result<Vec<_>,Fault>>()?;
    if let (Some(shape),Some(value))=(&self.function.signature.result,&reply){
     shape.validate_verified_value(value).map_err(|e|Fault::InvalidValue(e.0))?;
    }
    for (shape,value) in self.function.captures.iter().zip(&state){
     shape.validate_verified_value(value).map_err(|e|Fault::InvalidValue(e.0))?;
    }
    Ok(Completed{reply,state})
 }
 /// One fuel unit per block entry (including all Phis), operation or
 /// terminator. Budget=0 yields before touching the next instruction.
 /// Yield preserves the exact SSA execution position, with NO restart.
 pub fn poll(&mut self,budget:u32)->Poll{self.drive(budget,None)}
 fn drive(&mut self,mut fuel:u32,cancel:Option<&AtomicBool>)->Poll{
  if self.terminal{return Poll::Failed(Fault::AlreadyFinished);}
  loop{
   if cancel.is_some_and(|flag|flag.load(Ordering::Acquire)){
    self.terminal=true;self.clear_values();return Poll::Failed(Fault::Cancelled);
   }
   if fuel==0{return Poll::Yielded;}
   let result=self.take_jit_body().and_then(|pin|{
    let outcome=pin.1.run(&mut resumable_jit::MachineHost{machine:self,cancel},&mut fuel);
    self.active_body=Some(pin);
    outcome
   });
   match result{
    Ok(resumable_jit::Stop::Yielded)=>return Poll::Yielded,
    Ok(resumable_jit::Stop::Await)=>return Poll::Failed(Fault::InvalidPlan("inline await outside async frame".into())),
    Ok(resumable_jit::Stop::Switched)=>{},
    Ok(resumable_jit::Stop::Complete(out))=>{self.terminal=true;self.clear_values();return Poll::Complete(out);}
    Err(e)=>{
     match self.try_catch_fault(&e,false){
      Ok(true)=>continue,
      Ok(false)=>{
       let e=e.normalize_uncaught_top_level();
       self.terminal=true;self.clear_values();return Poll::Failed(e);
      }
      Err(fatal)=>{
       let fatal=fatal.normalize_uncaught_top_level();
       self.terminal=true;self.clear_values();return Poll::Failed(fatal);
      }
     }
    }
   }
  }
 }
}
macro_rules! checked_integer_binary{
  ($op:expr,$left:expr,$right:expr,$number:expr,$boolean:expr)=>{{
   let (left,right)=($left,$right);
   match $op{
    Binary::Add=>left.checked_add(right).map($number),
    Binary::Subtract=>left.checked_sub(right).map($number),
    Binary::Multiply=>left.checked_mul(right).map($number),
    Binary::Divide=>left.checked_div(right).map($number),
    Binary::Remainder=>left.checked_rem(right).map($number),
    Binary::Bits(celc_parser::bitwise::Bitwise::And)=>Some(($number)(left&right)),
    Binary::Bits(celc_parser::bitwise::Bitwise::Xor)=>Some(($number)(left^right)),
    Binary::Bits(celc_parser::bitwise::Bitwise::Or)=>Some(($number)(left|right)),
    Binary::Bits(celc_parser::bitwise::Bitwise::Left)=>u32::try_from(right).ok().and_then(|count|left.checked_shl(count)).map($number),
    Binary::Bits(celc_parser::bitwise::Bitwise::Right)=>u32::try_from(right).ok().and_then(|count|left.checked_shr(count)).map($number),
    Binary::Less=>Some(($boolean)(left<right)),
    Binary::LessEqual=>Some(($boolean)(left<=right)),
    Binary::Greater=>Some(($boolean)(left>right)),
    Binary::GreaterEqual=>Some(($boolean)(left>=right)),
    Binary::NotEqual=>Some(($boolean)(left!=right)),
   }
  }}
}
use checked_integer_binary;
macro_rules! float_binary{
  ($op:expr,$left:expr,$right:expr,$number:expr,$boolean:expr)=>{{
   let (left,right)=($left,$right);
   match $op{
    Binary::Add=>($number)(left+right),
    Binary::Subtract=>($number)(left-right),
    Binary::Multiply=>($number)(left*right),
    Binary::Divide=>($number)(left/right),
    Binary::Remainder=>($number)(left%right),
    Binary::Bits(_)=>unreachable!("verified bitwise operations require integers"),
    Binary::Less=>($boolean)(left<right),
    Binary::LessEqual=>($boolean)(left<=right),
    Binary::Greater=>($boolean)(left>right),
    Binary::GreaterEqual=>($boolean)(left>=right),
    Binary::NotEqual=>($boolean)(left!=right),
   }
  }}
}
use float_binary;
fn binary(op:Binary,left:&Value,right:&Value)->Result<Value,Fault>{
 use celc_mir::sum_layout::{FloatValue,WideValue};
 match (left,right){
  (Value::I64(a),Value::I64(b))=>checked_integer_binary!(op,*a,*b,Value::I64,Value::Bool).ok_or(Fault::Arithmetic),
  (Value::U64(a),Value::U64(b))=>checked_integer_binary!(op,*a,*b,Value::U64,Value::Bool).ok_or(Fault::Arithmetic),
  (Value::Wide(WideValue::I128(a)),Value::Wide(WideValue::I128(b)))=>
   checked_integer_binary!(op,*a,*b,|value|Value::Wide(WideValue::I128(value)),Value::Bool).ok_or(Fault::Arithmetic),
  (Value::Wide(WideValue::U128(a)),Value::Wide(WideValue::U128(b)))=>
   checked_integer_binary!(op,*a,*b,|value|Value::Wide(WideValue::U128(value)),Value::Bool).ok_or(Fault::Arithmetic),
  (Value::Char(a),Value::Char(b))=>Ok(Value::Bool(match op{
   Binary::NotEqual=>a!=b,Binary::Less=>a<b,Binary::LessEqual=>a<=b,
   Binary::Greater=>a>b,Binary::GreaterEqual=>a>=b,
   _=>return Err(Fault::InvalidPlan("invalid character operator".into())),
  })),
  (Value::Float(FloatValue::F32(a)),Value::Float(FloatValue::F32(b)))=>
   Ok(float_binary!(op,f32::from_bits(*a),f32::from_bits(*b),|n:f32|Value::Float(FloatValue::F32(n.to_bits())),Value::Bool)),
  (Value::Float(FloatValue::F64(a)),Value::Float(FloatValue::F64(b)))=>
   Ok(float_binary!(op,f64::from_bits(*a),f64::from_bits(*b),|n:f64|Value::Float(FloatValue::F64(n.to_bits())),Value::Bool)),
  (Value::Bool(a),Value::Bool(b)) if op==Binary::NotEqual=>
   Ok(Value::Bool(a!=b)),
  (Value::Text(a),Value::Text(b)) if op==Binary::NotEqual=>Ok(Value::Bool(a!=b)),
  (Value::Atom(a),Value::Atom(b)) if op==Binary::NotEqual=>Ok(Value::Bool(a!=b)),
  _=>Err(Fault::InvalidPlan("invalid binary operands".into())),
 }
}
/// Scheduler task holds the original image pin across runnable/yielded
/// states. Cancellation is observed at the next instruction boundary.
pub struct Task{
 machine:Mutex<Machine>,
 result:Mutex<Option<Poll>>,
 cancelled:AtomicBool,
 finished:AtomicBool,
 admitted:AtomicBool,
 park_requested:AtomicBool,
 parked:AtomicBool,
}
impl Task{
 pub(crate) fn with_functions(
  code:Arc<CodeImage>,function:Arc<Function>,
  functions:Arc<HashMap<String,Arc<Function>>>,parameters:&[Value]
 )->Result<Arc<Self>,Fault>{
  let machine=Machine::with_functions(code,function,functions,parameters)?;
  Ok(Arc::new(Self{machine:Mutex::new(machine),
   result:Mutex::new(None),cancelled:AtomicBool::new(false),
   finished:AtomicBool::new(false),admitted:AtomicBool::new(false),
   park_requested:AtomicBool::new(false),parked:AtomicBool::new(false)}))
 }
 pub fn new(
  code:Arc<CodeImage>,function:Arc<Function>,
  signatures:&HashMap<String,Signature>,parameters:&[Value]
 )->Result<Arc<Self>,Fault>{
  let machine=Machine::new(code,function,signatures,parameters)?;
  Ok(Arc::new(Self{machine:Mutex::new(machine),
   result:Mutex::new(None),cancelled:AtomicBool::new(false),
   finished:AtomicBool::new(false),admitted:AtomicBool::new(false),
   park_requested:AtomicBool::new(false),parked:AtomicBool::new(false)}))
 }
 /// Transfer the terminal result to one consumer at most. Caller must
 /// validate and atomically publish the returned state and reply.
 pub fn take_result(&self)->Option<Poll>{lock(&self.result).take()}
 pub fn is_finished(&self)->bool{self.finished.load(Ordering::Acquire)}
 pub fn cancel(&self){
  // These two atomics participate in a store/load handshake with parking.
  // SeqCst prevents both sides from observing the other's old false value.
  self.cancelled.store(true,Ordering::SeqCst);
  // A parked task has no future scheduler turn to observe cancellation.
  // Its machine lock is only contended by park completion/checkpoint work.
  if self.parked.load(Ordering::SeqCst){
   let mut machine=lock(&self.machine);
   if !self.finished.load(Ordering::Acquire){
    machine.terminal=true;machine.clear_values();
    *lock(&self.result)=Some(Poll::Failed(Fault::Cancelled));
    self.finished.store(true,Ordering::Release);self.parked.store(false,Ordering::Release);
   }
  }
 }
 /// Ask the Scheduler to stop requeuing after the current step budget.
 /// A parked task is still resumable and holds its CodeImage pin.
 pub fn request_park(&self)->bool{
  if self.finished.load(Ordering::Acquire){return false;}
  self.park_requested.store(true,Ordering::Release);
  true
 }
 pub fn is_parked(&self)->bool{self.parked.load(Ordering::Acquire)}
 /// Consume the ONLY schedulable instance of this task and export its
 /// typed MIR state. Task remains terminal; never run both original and
 /// restored continuations as separate Actor messages.
 pub fn take_parked_checkpoint(&self)->Result<Vec<u8>,Fault>{
  let mut machine=lock(&self.machine);
  if !self.parked.load(Ordering::Acquire)||
     self.finished.load(Ordering::Acquire){
   return Err(Fault::InvalidPlan(
    "Task must be parked and unfinished before checkpoint".into()
   ));
  }
  let checkpoint=machine.checkpoint()?;
  machine.terminal=true;
  machine.clear_values();
  self.finished.store(true,Ordering::Release);
  self.parked.store(false,Ordering::Release);
  Ok(checkpoint)
 }
 /// Restore exactly the original verified MIR and CodeImage into a new
 /// scheduler task. Caller must own the previously detached checkpoint.
 pub fn restore(
  code:Arc<CodeImage>,function:Arc<Function>,
  signatures:&HashMap<String,Signature>,bytes:&[u8]
 )->Result<Arc<Self>,Fault>{
  let machine=Machine::restore(code,function,signatures,bytes)?;
  Ok(Arc::new(Self{
   machine:Mutex::new(machine),result:Mutex::new(None),
   cancelled:AtomicBool::new(false),finished:AtomicBool::new(false),
   admitted:AtomicBool::new(false),park_requested:AtomicBool::new(false),
   parked:AtomicBool::new(false),
  }))
 }
 pub fn cursor(&self)->Cursor{lock(&self.machine).cursor()}
 pub fn code_image(&self)->Arc<CodeImage>{lock(&self.machine).code_image()}
 /// Exactly one enqueue owns the scheduling token for the lifetime
 /// of the task. A second queue entry could otherwise race the first
 /// and publish two terminal results after a Yield.
 pub fn enqueue(self:&Arc<Self>,scheduler:&SchedulerHandle)->bool{
  if self.finished.load(Ordering::Acquire)||
     self.admitted.compare_exchange(false,true,
      Ordering::AcqRel,Ordering::Acquire).is_err(){
   return false;
  }
  if scheduler.enqueue(Arc::clone(self) as Arc<dyn Runnable>){
   true
  }else{
   self.admitted.store(false,Ordering::Release);false
  }
 }
 pub fn run_slice(&self,budget:usize)->bool{
  <Self as Runnable>::run(self,budget)
 }
}
impl Runnable for Task{
 fn run(&self,budget:usize)->bool{
  if self.finished.load(Ordering::Acquire){return false;}
  let quantum=budget as u32;
  let mut machine=lock(&self.machine);
  if machine.is_finished(){return false;}
  if self.park_requested.load(Ordering::Acquire){
   self.parked.store(true,Ordering::SeqCst);
   if !self.cancelled.load(Ordering::SeqCst){return false;}
   self.parked.store(false,Ordering::Release);
  }
  let next=machine.drive(quantum,Some(&self.cancelled));
  if next==Poll::Yielded{
   if self.park_requested.load(Ordering::Acquire){
    self.parked.store(true,Ordering::SeqCst);
    if !self.cancelled.load(Ordering::SeqCst){return false;}
    self.parked.store(false,Ordering::Release);
    let cancelled=machine.drive(0,Some(&self.cancelled));
    *lock(&self.result)=Some(cancelled);self.finished.store(true,Ordering::Release);return false;
   }
   return true;
  }
  *lock(&self.result)=Some(next);
  self.finished.store(true,Ordering::Release);
  false
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use cel_code_lifetime::{CodeImage,CodeRegistry};
 use celc_parser::parse;
 fn sample()->(Arc<Function>,HashMap<String,Signature>){
  let ast=parse(r#"
   advance(counter:u64,latest:Option<Result<u64,bool>>,limit:u64):Option<Result<u64,bool>> ->
    while counter<limit{
     counter+=1,
     if counter==2 -> begin continue end end,
     latest=Some(Ok(counter)),
     if counter==6 -> begin break end end
    },
    return latest
   .
  "#).unwrap();
  let capture=HashMap::from([(
   "advance".into(),vec!["counter".into(),"latest".into()]
  )]);
  let mut functions=nested::lower_with_captures(&ast,&capture).unwrap();
  let function=Arc::new(functions.remove(0));
  let signatures=HashMap::from([(
   function.name.clone(),function.signature.clone()
  )]);
  (function,signatures)
 }
 fn image()->Arc<CodeImage>{
  Arc::new(CodeImage::new(1,[42;32],1,()))
 }
 fn arguments()->Vec<Value>{
  vec![Value::U64(0),Value::None,Value::U64(8)]
 }
 fn expected()->Completed{
  let last=Value::Some(Box::new(Value::Ok(Box::new(Value::U64(6)))));
  Completed{reply:Some(last.clone()),state:vec![Value::U64(6),last]}
 }
 #[test]
 fn parked_frames_compute_register_layout_without_artificial_cap(){
  assert_eq!(frame_budget(&vec![ValueShape::I64;2_049]).unwrap(),2_049*8);
  let deep=ValueShape::Option(Box::new(ValueShape::Result(
   Box::new(ValueShape::U64),Box::new(ValueShape::Bool)
  )));
  assert!(frame_budget(&vec![deep;2_049]).is_ok());
  assert_eq!(frame_budget(&[ValueShape::U64,ValueShape::Bool]).unwrap(),9);
 }
 fn execute_sequence_source(source:&str,parameters:&[Value])->Poll{
  let ast=parse(source).unwrap();
  let captures=HashMap::from([("work".into(),Vec::new())]);
  let function=Arc::new(nested::lower_with_captures(&ast,&captures).unwrap().remove(0));
  let signatures=HashMap::from([(function.name.clone(),function.signature.clone())]);
  let mut machine=Machine::new(image(),function,&signatures,parameters).unwrap();
  for _ in 0..1000{
   let result=machine.poll(1);
   if result!=Poll::Yielded{return result;}
  }
  panic!("sequence test did not terminate")
 }
 #[test]
 fn snapshot_slice_yields_keep_values_and_reject_dynamic_bounds(){
  let source="work(values:[i64;3],start:i64,stop:i64):[i64] -> part=values[start..stop],part[0]+=10,part.";
  let array=Value::Array(vec![Value::I64(1),Value::I64(2),Value::I64(3)]);
  assert_eq!(execute_sequence_source(source,&[array.clone(),Value::I64(1),Value::I64(3)]),
   Poll::Complete(Completed{reply:Some(Value::Slice(vec![Value::I64(12),Value::I64(3)])),state:vec![]}));
  for (start,end) in [(-1,2),(2,1),(0,4),(1,1)]{
   assert!(matches!(execute_sequence_source(source,&[array.clone(),Value::I64(start),Value::I64(end)]),
    Poll::Failed(Fault::InvalidValue(_))));
  }
 }
 #[test]
 fn text_ranges_check_utf8_boundaries_and_concat_capacity(){
  let source="work(text:String,start:i64,stop:i64):String -> str_slice(text,start,stop).";
  let text=Value::Text("你好\0".into());
  assert_eq!(execute_sequence_source(source,&[text.clone(),Value::I64(0),Value::I64(7)]),
   Poll::Complete(Completed{reply:Some(text.clone()),state:vec![]}));
  for (start,end) in [(1,3),(-1,3),(0,8),(6,2)]{
   assert!(matches!(execute_sequence_source(source,&[text.clone(),Value::I64(start),Value::I64(end)]),
    Poll::Failed(Fault::InvalidValue(_))));
  }
  let concat="work(a:String,b:String):String -> str_concat(a,b).";
  assert_eq!(execute_sequence_source(concat,&[Value::Text("x".repeat(240)),Value::Text("y".into())]),
   Poll::Complete(Completed{reply:Some(Value::Text(format!("{}y","x".repeat(240)))),state:vec![]}));
 }
 #[test]
 fn aggregate_operations_and_named_tags_survive_single_instruction_yields(){
  let ast=parse(r#"
   struct Point{x:i64,y:i64}
   enum Action{Idle,Reset,Set(Point)}
   update(state:Point):i64 ->
    action:Action=Action::Set(Point{y:state.y,x:state.x+1}),
    case action of
     Action::Idle -> begin state.x=0 end;
     Action::Reset -> begin state.y=0 end;
     Action::Set(next) -> begin state=next end
    end,
    state.y+=1,
    state.x+state.y
   .
  "#).unwrap();
  let captures=HashMap::from([("update".into(),vec!["state".into()])]);
  let function=Arc::new(nested::lower_with_captures(&ast,&captures).unwrap().remove(0));
  let signatures=HashMap::from([(function.name.clone(),function.signature.clone())]);
  let parameters=[Value::Record(vec![Value::I64(2),Value::I64(5)])];
  let mut machine=Machine::new(image(),function,&signatures,&parameters).unwrap();
  let mut terminal=Poll::Yielded;
  for _ in 0..1000{
   terminal=machine.poll(1);
   if terminal!=Poll::Yielded{break;}
  }
  assert_eq!(terminal,Poll::Complete(Completed{
   reply:Some(Value::I64(9)),
   state:vec![Value::Record(vec![Value::I64(3),Value::I64(6)])],
  }));
 }
 #[test]
 fn one_instruction_quantum_preserves_exact_loop_phi_and_nested_values(){
  let (function,sigs)=sample();
  let mut full=Machine::new(image(),Arc::clone(&function),&sigs,&arguments()).unwrap();
  let single=full.poll(20_000);
  assert_eq!(single,Poll::Complete(expected()));
  let mut paused=Machine::new(image(),function,&sigs,&arguments()).unwrap();
  assert_eq!(paused.poll(0),Poll::Yielded);
  assert_eq!(paused.cursor(),Cursor{
   block:0,next_op:0,entered:false,predecessor:None
  });
  let mut yields=0;
  let output=loop{
   let next=paused.poll(1);
   match next{
    Poll::Yielded=>{yields+=1;assert!(yields<30_000);}
    terminal=>break terminal,
   }
  };
  assert!(yields>20);
  assert_eq!(output,single);
  assert!(paused.is_finished());
  assert_eq!(paused.poll(1),Poll::Failed(Fault::AlreadyFinished));
 }
 #[test]
 fn checked_arithmetic_fault_is_terminal_without_state_publication(){
  let ast=parse(
   "inc(value:u64):u64 -> value+=1,return value."
  ).unwrap();
  let captures=HashMap::from([("inc".into(),vec!["value".into()])]);
  let function=Arc::new(nested::lower_with_captures(&ast,&captures)
   .unwrap().remove(0));
  let sig=HashMap::from([(function.name.clone(),function.signature.clone())]);
  let mut machine=Machine::new(image(),function,&sig,&[Value::U64(u64::MAX)]).unwrap();
  assert_eq!(machine.poll(100),Poll::Failed(Fault::Arithmetic));
  assert_eq!(machine.poll(100),Poll::Failed(Fault::AlreadyFinished));
 }
 #[test]
 fn resumable_admission_rejects_external_calls_and_type_erasure(){
  let ast=parse(
   "helper(v:u64):u64 -> return v. invoke(v:u64):u64 -> return helper(v)."
  ).unwrap();
  let captures=HashMap::from([("invoke".into(),vec!["v".into()])]);
  let functions=nested::lower_with_captures(&ast,&captures).unwrap();
  let sigs=functions.iter().map(|f|(f.name.clone(),f.signature.clone()))
   .collect::<HashMap<_,_>>();
  let invoke=Arc::new(functions.into_iter().find(|f|f.name=="invoke").unwrap());
  assert!(matches!(
   Machine::new(image(),Arc::clone(&invoke),&sigs,&[Value::U64(4)]),
   Err(Fault::InvalidPlan(_))
  ));
  let (function,sigs)=sample();
  assert!(matches!(
   Machine::new(image(),function,&sigs,&[
    Value::I64(0),Value::None,Value::U64(8)
   ]),Err(Fault::InvalidValue(_))
  ));
 }
 #[test]
 fn cancelled_task_has_no_captured_state_or_double_completion(){
  let (function,sigs)=sample();
  let task=Task::new(image(),function,&sigs,&arguments()).unwrap();
  assert!(task.run_slice(4));
  let stopped_at=task.cursor();
  assert!(stopped_at.entered);
  task.cancel();
  assert!(!task.run_slice(4));
  assert_eq!(task.take_result(),Some(Poll::Failed(Fault::Cancelled)));
  assert_eq!(task.take_result(),None);
  assert!(!task.run_slice(4));
 }
 #[test]
 fn old_code_image_cannot_retire_while_continuation_is_yielded(){
  let registry=CodeRegistry::new(CodeImage::new(1,[1;32],1,()),2).unwrap();
  registry.stage(CodeImage::new(2,[2;32],1,())).unwrap();
  let pin=registry.pin(2).unwrap();
  let (function,sigs)=sample();
  let machine=Machine::new(Arc::clone(&pin),function,&sigs,&arguments()).unwrap();
  drop(pin);
  assert!(!registry.retire_if_unpinned(2));
  assert_eq!(machine.code_version(),2);
  drop(machine);
  assert!(registry.retire_if_unpinned(2));
 }
 #[test]
 fn work_stealing_scheduler_requeues_same_cursor_until_completion(){
  use cel_scheduler::Scheduler;
  let mut scheduler=Scheduler::new(2,3);
  let (function,sigs)=sample();
  let task=Task::new(image(),function,&sigs,&arguments()).unwrap();
  assert!(task.enqueue(&scheduler.handle()));
  assert!(!task.enqueue(&scheduler.handle()));
  let deadline=std::time::Instant::now()+std::time::Duration::from_secs(5);
  while !task.is_finished()&&std::time::Instant::now()<deadline{
   std::thread::sleep(std::time::Duration::from_millis(1));
  }
  assert!(task.is_finished(),"Actor continuation did not complete under work stealing");
  assert_eq!(task.take_result(),Some(Poll::Complete(expected())));
  assert_eq!(task.take_result(),None);
  scheduler.shutdown();
 }
}

thread_local! {
 #[allow(clippy::vec_box)]
 static VALUE_BOX_POOL: std::cell::RefCell<Vec<Box<Value>>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[inline]
pub(crate) fn box_value(value: Value) -> Box<Value> {
 let recycled = VALUE_BOX_POOL.try_with(|pool| pool.borrow_mut().pop()).ok().flatten();
 if let Some(mut b) = recycled {
  *b = value;
  b
 } else {
  Box::new(value)
 }
}

#[inline]
pub(crate) fn unbox_value(mut boxed: Box<Value>) -> Value {
 let inner = std::mem::replace(&mut *boxed, Value::None);
 let _ = VALUE_BOX_POOL.try_with(|pool| {
  let mut guard = pool.borrow_mut();
  if guard.len() < 16 {
   guard.push(boxed);
  }
 });
 inner
}

#[cfg(test)]
mod six_gates_audit_tests;
