//! Resumable, closed-world calls shared by Actor and async MIR machines.
//! Parent SSA frames remain pinned to the same CodeImage across yields.
use std::collections::HashMap;
use std::sync::{Arc,OnceLock};
use cel_code_lifetime::CodeImage;
use celc_mir::nested::{self,Function,Op,Reg,Signature};
use celc_mir::sum_layout::Value;
use crate::{Completed,Cursor,Fault,Machine,RegisterBudget,RegisterBuffers};

pub(crate) type DiagnosticLocation = (String, usize, usize, Option<String>, Option<nested::SourceLoc>);
pub enum DynamicReturnAdapter {
 Tag(u32),
 Nil,
 Custom(Box<dyn FnOnce(Option<Value>) -> Result<Value, String> + Send>),
}
impl DynamicReturnAdapter {
 fn adapt(self, value: Option<Value>) -> Result<Value, String> {
  match self {
   Self::Tag(tag) => match value {
    Some(v) => Ok(Value::Variant { tag, payload: Some(Box::new(v)) }),
    None => Err("invalid return value".into()),
   },
   Self::Nil => match value {
    None => Ok(Value::Variant { tag: 0, payload: None }),
    Some(_) => Err("invalid return value".into()),
   },
   Self::Custom(f) => f(value),
  }
 }
}
pub enum DynamicArgs {
 Small([Option<Value>; 4], u8),
 Heap(Vec<Value>),
}
impl DynamicArgs {
 pub fn len(&self) -> usize {
  match self {
   Self::Small(_, n) => *n as usize,
   Self::Heap(v) => v.len(),
  }
 }
 pub fn is_empty(&self) -> bool { self.len() == 0 }
}
struct SavedModule{
 functions:Arc<HashMap<String,Arc<Function>>>,
 targets:Arc<[CallTarget]>,
 jit:Option<Arc<crate::resumable_jit::Cache>>,
 return_adapter:DynamicReturnAdapter,
}
#[derive(Clone)]
pub struct DynamicModule{
 functions:Arc<HashMap<String,Arc<Function>>>,
 targets:Arc<[CallTarget]>,
 ids:Arc<HashMap<String,usize>>,
 jit:Arc<crate::resumable_jit::Cache>,
}
impl DynamicModule{
 pub fn compile(functions:Vec<Function>)->Result<Self,Fault>{
  if functions.is_empty(){return Err(invalid("dynamic module requires at least one function"));}
  let map:HashMap<String,Arc<Function>>=functions.into_iter().map(|f|(f.name.clone(),Arc::new(f))).collect();
  let functions=Arc::new(map);
  let reserved=nested::intrinsic_signatures();
  let mut signatures:HashMap<String,Signature>=reserved.clone();
  signatures.extend(functions.iter().map(|(name,f)|(name.clone(),f.signature.clone())));
  for (name,body) in functions.iter(){
   if name!=&body.name||reserved.contains_key(name){return Err(invalid("invalid/reserved dynamic function name"));}
   crate::frame_budget(&body.kinds)?;
   nested::verify(body,&signatures).map_err(|error|invalid(error.0))?;
  }
  let bodies:Vec<_>=functions.values().collect();
  let ids_u16:HashMap<_,_>=bodies.iter().enumerate().map(|(id,f)|(f.name.as_str(),id as u16)).collect();
  let ids:HashMap<String,usize>=bodies.iter().enumerate().map(|(id,f)|(f.name.clone(),id)).collect();
  let targets:Arc<[CallTarget]>=bodies.iter().map(|&body|{
   let vectors=celc_mir::vector_liveness::VectorPlan::build(body,None).map(Arc::new);
   let sites=body.blocks.iter().map(|block|{
    let mut sites=Vec::new();
    for (pc,op) in block.operations.iter().enumerate(){
     if let Op::Call{name,..}|Op::CallUnit{name,..}=op{
      if !(celc_mir::codecs::is_builtin(name)||celc_async_mir::owned::is_host_intrinsic(name)||nested::exc_intrinsic_signature(name).is_some()){
       if let Some(&id)=ids_u16.get(name.as_str()).filter(|_|crate::nif::parse_nif_callee(name).is_none()){
        sites.resize(pc+1,NO_CALL);sites[pc]=id;
       }
      }
     }
    }
    sites.into_boxed_slice()
   }).collect();
   CallTarget{function:Arc::clone(body),vectors,sites,compiled:OnceLock::new(),liveness:OnceLock::new()}
  }).collect();
  Ok(Self{functions,targets,ids:Arc::new(ids),jit:Arc::default()})
 }
 pub fn target_id(&self,symbol:&str)->Option<usize>{self.ids.get(symbol).copied()}
 /// Returns true while any in-flight `DynamicApplyPlan` or active/yielded actor call frame
 /// holds a live lease on this compiled dynamic module generation.
 pub fn is_in_use(&self)->bool{Arc::strong_count(&self.functions)>1}
}
pub(crate) struct Parent{
 target:usize,
 function:Arc<Function>,registers:Vec<Option<Value>>,cursor:Cursor,
 memory:Option<RegisterBudget>,destination:Option<Reg>,
 vectors:Option<Arc<celc_mir::vector_liveness::VectorPlan>>,
 saved_module:Option<SavedModule>,
}
pub(crate) struct State{
 pub(super) functions:Arc<HashMap<String,Arc<Function>>>,
 targets:Arc<[CallTarget]>,current:usize,
 spare:Vec<RegisterBuffers>,spare_bytes:usize,
 parents:Vec<Parent>,bytes:usize,storage_bytes:usize,
 dynamic_depth:usize,
 parents_dirty:bool,
}
// Validated functions are limited to 1024 per call graph.
const NO_CALL:u16=u16::MAX;
#[cfg(test)]
thread_local! {
 pub(crate) static REUSED_FRAMES:std::cell::Cell<u64>=const{std::cell::Cell::new(0)};
 pub(crate) static FRESH_FRAMES:std::cell::Cell<u64>=const{std::cell::Cell::new(0)};
}
struct CallTarget{
 function:Arc<Function>,
 vectors:Option<Arc<celc_mir::vector_liveness::VectorPlan>>,
 sites:Vec<Box<[u16]>>,
 compiled:OnceLock<Arc<crate::resumable_jit::Body>>,
 liveness:OnceLock<FunctionLiveness>,
}
/// Immutable, closed-world call metadata. Construction performs validation;
/// invocation still validates parameters and owns fresh registers/budgets.
#[derive(Clone)]
pub(crate) struct Prepared{
 function:Arc<Function>,functions:Arc<HashMap<String,Arc<Function>>>,
 vectors:Option<Arc<celc_mir::vector_liveness::VectorPlan>>,
 targets:Arc<[CallTarget]>,entry:usize,
 needs_calls:bool,
 pub(crate) jit:Arc<crate::resumable_jit::Cache>,
}
impl Prepared{
 #[inline]
 pub(crate) fn entry_function(&self) -> &Arc<Function> {
  &self.function
 }

 /// Compile exactly the synchronous graph reachable from this segment. Segment
 /// entry names and helpers belong to the same immutable source plan.
 #[allow(dead_code)]
 pub(crate) fn compile_into(&mut self,cache:Arc<crate::resumable_jit::Cache>)->Result<(),Fault>{
  let mut pending=vec![self.entry];let mut visited=vec![false;self.targets.len()];
  while let Some(id)=pending.pop(){
   if std::mem::replace(&mut visited[id],true){continue;}
   let target=&self.targets[id];
   let body=cache.get_with_helpers(&target.function,target.vectors.as_deref(),Some(&self.functions))?;
   let _=target.compiled.set(body);
   pending.extend(target.sites.iter().flat_map(|block|block.iter().copied())
    .filter(|&id|id!=NO_CALL).map(usize::from));
  }
  self.jit=cache;Ok(())
 }
}
fn invalid(message:impl Into<String>)->Fault{Fault::InvalidPlan(message.into())}
impl State{
 pub(crate) fn bytes(&self)->usize{self.bytes}
 pub(crate) fn clear(&mut self){
  for parent in self.parents.drain(..) {
   let costs = parent.memory.map_or_else(Vec::new, |m| m.costs);
   RegisterBuffers { registers: parent.registers, costs }.recycle();
  }
  for buf in self.spare.drain(..) {
   buf.recycle();
  }
  self.spare_bytes=0;self.bytes=0;self.storage_bytes=0;self.dynamic_depth=0;self.parents_dirty=false;
 }
 fn callee(&self,pc:Cursor)->Option<usize>{
  let id=*self.targets[self.current].sites.get(pc.block)?.get(pc.next_op)?;
  (id!=NO_CALL).then_some(usize::from(id))
 }
 pub(crate) fn body_slot(&self)->&OnceLock<Arc<crate::resumable_jit::Body>>{&self.targets[self.current].compiled}
 fn take_buffers(&mut self,slots:usize)->RegisterBuffers{
  let Some(i)=self.spare.iter().rposition(|b|b.registers.len()==slots) else{
   #[cfg(test)]
   FRESH_FRAMES.set(FRESH_FRAMES.get()+1);
   return RegisterBuffers::default()
  };
  #[cfg(test)]
  REUSED_FRAMES.set(REUSED_FRAMES.get()+1);
  let buffers=self.spare.swap_remove(i);
  self.spare_bytes-=buffers.retained_bytes();buffers
 }
 fn recycle(&mut self,mut buffers:RegisterBuffers){
  // Bound idle physical storage separately from guest-visible live frame costs.
  let bytes=buffers.retained_bytes();
  if bytes>0 && self.spare_bytes+bytes<=64*1024{
   buffers.registers.fill_with(||None);buffers.costs.clear();
   self.spare_bytes+=bytes;self.spare.push(buffers);
  }
 }
}
// Register counts and depth are bounded at admission (2048 slots, 128 frames).
fn register_storage(slots:usize)->usize{slots*(size_of::<Option<Value>>()+size_of::<usize>())}
impl Machine{
 #[cfg(test)]
 pub(crate) fn parent_registers(&self)->impl Iterator<Item=&[Option<Value>]>{
  self.calls.iter().flat_map(|calls|calls.parents.iter().map(|p|p.registers.as_slice()))
 }
 pub(crate) fn diagnostic_locations(&self)->Vec<DiagnosticLocation>{
  let mut locations=Vec::new();
  if let Some(calls)=&self.calls{
   for parent in calls.parents.iter().skip(calls.parents.len().saturating_sub(63)){
    let call_op=parent.cursor.next_op.saturating_sub(1);
    let loc=parent.function.location(parent.cursor.block,call_op);
    locations.push((crate::service_events::clipped(&parent.function.name,512),parent.cursor.block,parent.cursor.next_op,parent.function.file.clone(),loc));
   }
  }
  let loc=self.function.location(self.cursor.block,self.cursor.next_op);
  locations.push((crate::service_events::clipped(&self.function.name,512),self.cursor.block,self.cursor.next_op,self.function.file.clone(),loc));
  locations
 }
 pub(crate) fn live_register_bytes(&self)->Result<usize,Fault>{
  self.memory.as_ref().map(|memory|memory.live).ok_or_else(||invalid("missing register memory accounting"))
 }
 pub(crate) fn register_bytes(&self,reg:Reg)->Result<usize,Fault>{
  if self.registers.get(reg.0).is_none_or(Option::is_none){return Err(invalid("unavailable budget operand"));}
  self.memory.as_ref().and_then(|memory|memory.costs.get(reg.0)).copied()
   .ok_or_else(||invalid("missing register memory accounting"))
 }
 pub(crate) fn managed_memory_bytes(&self)->Result<usize,Fault>{
  let mut bytes=self.memory.as_ref().map_or(0,|memory|memory.live)
   .checked_add(register_storage(self.registers.len())).ok_or(Fault::MemoryExceeded)?;
  if let Some(calls)=&self.calls{
   bytes=bytes.checked_add(calls.bytes).and_then(|v|v.checked_add(calls.storage_bytes)).ok_or(Fault::MemoryExceeded)?;
  }
  Ok(bytes)
 }
 pub(crate) fn with_functions(
  code:Arc<CodeImage>,function:Arc<Function>,
  functions:Arc<HashMap<String,Arc<Function>>>,parameters:&[Value],
 )->Result<Self,Fault>{
  Self::with_functions_profile(code,function,functions,parameters,false)
 }
 pub(crate) fn with_output_functions_owned(code:Arc<CodeImage>,function:Arc<Function>,functions:Arc<HashMap<String,Arc<Function>>>,parameters:Vec<Value>)->Result<Self,Fault>{
  let mut prepared=Self::prepare_functions(function,functions,true)?;
  prepared.jit=Arc::new(crate::resumable_jit::Cache::with_segments([prepared.function.name.clone()]));
  Self::with_prepared_functions_owned(code,&prepared,parameters)
 }
 fn with_functions_profile(code:Arc<CodeImage>,function:Arc<Function>,functions:Arc<HashMap<String,Arc<Function>>>,parameters:&[Value],output:bool)->Result<Self,Fault>{
  let prepared=Self::prepare_functions(function,functions,output)?;
  Self::with_prepared_functions(code,&prepared,parameters)
 }
 pub(crate) fn prepare_functions(function:Arc<Function>,functions:Arc<HashMap<String,Arc<Function>>>,output:bool)->Result<Prepared,Fault>{
  let _profile=crate::perf::Span::new(crate::perf::Stage::MachineVerify);
  if functions.is_empty(){return Err(invalid("call program requires at least one function"));}
  if functions.get(&function.name).is_none_or(|registered|registered.as_ref()!=function.as_ref()){
   return Err(invalid("call entry differs from its registered function"));
  }
  let reserved=nested::intrinsic_signatures();
  let mut signatures:HashMap<String,Signature>=if output{reserved.clone()}else{nested::value_intrinsic_signatures()};
  signatures.extend(functions.iter().map(|(name,function)|(name.clone(),function.signature.clone())));
  for (name,body) in functions.iter(){
   if name!=&body.name||reserved.contains_key(name){return Err(invalid("invalid/reserved call function name"));}
   crate::frame_budget(&body.kinds)?;
   nested::verify(body,&signatures).map_err(|error|invalid(error.0))?;
   for operation in body.blocks.iter().flat_map(|block|&block.operations){
    if let Op::Call{name,..}|Op::CallUnit{name,..}=operation{
     if output&&celc_async_mir::owned::is_host_intrinsic(name)||celc_mir::codecs::is_builtin(name)||celc_mir::const_table::is_const_table(name)||nested::exc_intrinsic_signature(name).is_some(){continue;}
     let callee=functions.get(name).ok_or_else(||invalid(format!("unresolved helper {name}")))?;
     if callee.recoverable||!callee.captures.is_empty(){
      return Err(invalid("ordinary helpers cannot invoke an Actor capture entry"));
     }
    }
   }
  }
  let needs_calls=function.blocks.iter().flat_map(|block|&block.operations)
   .any(|operation|matches!(operation,Op::Call{..}|Op::CallUnit{..}));
  let vectors=celc_mir::vector_liveness::VectorPlan::build(&function,None).map(Arc::new);
  let bodies:Vec<_>=functions.values().collect();
  let ids:HashMap<_,_>=bodies.iter().enumerate().map(|(id,f)|(f.name.as_str(),id as u16)).collect();
  let entry=usize::from(ids[function.name.as_str()]);
  let targets=bodies.iter().map(|&body|{
   let vectors=if body.name==function.name{vectors.clone()}else{celc_mir::vector_liveness::VectorPlan::build(body,None).map(Arc::new)};
   let sites=body.blocks.iter().map(|block|{
    let mut sites=Vec::new();
    for (pc,op) in block.operations.iter().enumerate(){
     if let Op::Call{name,..}|Op::CallUnit{name,..}=op{
      if !(celc_mir::codecs::is_builtin(name) || nested::exc_intrinsic_signature(name).is_some() || output && celc_async_mir::owned::is_host_intrinsic(name)) {
       if let Some(&id)=ids.get(name.as_str()).filter(|_|crate::nif::parse_nif_callee(name).is_none()){
        sites.resize(pc+1,NO_CALL);sites[pc]=id;
       }
      }
     }
    }
    sites.into_boxed_slice()
   }).collect();
   CallTarget{function:body.clone(),vectors,sites,compiled:OnceLock::new(),liveness:OnceLock::new()}
  }).collect();
  Ok(Prepared{function,functions,vectors,targets,entry,needs_calls,jit:Arc::default()})
 }
 pub(crate) fn with_prepared_functions(code:Arc<CodeImage>,prepared:&Prepared,parameters:&[Value])->Result<Self,Fault>{
  Self::with_prepared_functions_owned(code,prepared,parameters.to_vec())
 }
 pub(crate) fn with_prepared_functions_owned(code:Arc<CodeImage>,prepared:&Prepared,parameters:Vec<Value>)->Result<Self,Fault>{
  Self::with_prepared_functions_reusing(code,prepared,parameters,false,RegisterBuffers::default())
 }
 pub(crate) fn with_prepared_functions_reusing(code:Arc<CodeImage>,prepared:&Prepared,parameters:Vec<Value>,verified:bool,buffers:RegisterBuffers)->Result<Self,Fault>{
  let mut machine=Self::frame_owned_reusing(code,Arc::clone(&prepared.function),&HashMap::new(),parameters,prepared.function.recoverable,true,verified,buffers)?;
  machine.vectors=prepared.vectors.clone();
  machine.jit=Some(Arc::clone(&prepared.jit));
  if let Some(body)=prepared.targets[prepared.entry].compiled.get(){
   machine.active_body=Some((Arc::clone(&prepared.function),Arc::clone(body)));
  }
  if prepared.needs_calls{machine.calls=Some(State{functions:Arc::clone(&prepared.functions),targets:prepared.targets.clone(),current:prepared.entry,parents:Vec::new(),spare:Vec::new(),spare_bytes:0,bytes:0,storage_bytes:0,dynamic_depth:0,parents_dirty:false});}
  Ok(machine)
 }
 /// Switch an existing `Machine` in-place to another prepared segment of the
 /// same async function, reusing `code`, `jit`, `registers`, and `memory.costs`
 /// without atomic refcount churn or heap reallocations.
 pub(crate) fn switch_prepared_segment(&mut self,prepared:&Prepared,parameters:Vec<Value>)->Result<(),Fault>{
  if parameters.len()!=prepared.function.parameters.len(){
   return Err(Fault::InvalidValue("Actor parameter count mismatch".into()));
  }
  let regs_len=prepared.function.kinds.len();
  self.registers.clear();
  self.registers.resize_with(regs_len,||None);
  let mut live=0usize;
  if let Some(memory)=&mut self.memory{
   memory.costs.clear();
   memory.costs.resize(regs_len,0);
   memory.views=None;
   for (r,value) in prepared.function.parameters.iter().copied().zip(parameters){
    let cost=crate::eval::typed_logical_bytes(&value,&prepared.function.kinds[r.0])?;
    live=live.checked_add(cost)
     .ok_or_else(||Fault::InvalidValue("managed frame logical value byte count overflow".into()))?;
    memory.costs[r.0]=cost;
    self.registers[r.0]=Some(value);
   }
   memory.live=live;
  }else{
   for (r,value) in prepared.function.parameters.iter().copied().zip(parameters){
    self.registers[r.0]=Some(value);
   }
  }
  self.function=Arc::clone(&prepared.function);
  self.vectors=prepared.vectors.clone();
  self.active_body=prepared.targets[prepared.entry].compiled.get()
   .map(|body|(Arc::clone(&prepared.function),Arc::clone(body)));
  self.calls=if prepared.needs_calls{
   Some(State{functions:Arc::clone(&prepared.functions),targets:prepared.targets.clone(),current:prepared.entry,parents:Vec::new(),spare:Vec::new(),spare_bytes:0,bytes:0,storage_bytes:0,dynamic_depth:0,parents_dirty:false})
  }else{None};
  self.cursor=crate::Cursor{block:0,next_op:0,entered:false,predecessor:None};
  self.terminal=false;
  self.exc=None;
  Ok(())
 }
 /// Rebind an inline-suspended machine to an identical newer `CodeImage` and
 /// `Prepared` segment so no old `CodeImage` or JIT cache stays pinned.
 pub(crate) fn rebind_prepared(&mut self,image:Arc<CodeImage>,prepared:Option<&Prepared>){
  self.code=image;
  let Some(prepared)=prepared else{return;};
  self.jit=Some(Arc::clone(&prepared.jit));
  if let Some(calls)=&mut self.calls{
   let lookup=|name:&str|prepared.targets.iter().position(|t|t.function.name==name);
   let current=lookup(&self.function.name).unwrap_or(prepared.entry);
   calls.functions=Arc::clone(&prepared.functions);
   calls.targets=prepared.targets.clone();
   calls.current=current;
   let target=&calls.targets[current];
   self.function=Arc::clone(&target.function);
   self.vectors=target.vectors.clone();
   self.active_body=target.compiled.get().map(|body|(Arc::clone(&target.function),Arc::clone(body)));
   for parent in &mut calls.parents{
    if let Some(id)=lookup(&parent.function.name){
     parent.target=id;
     let target=&calls.targets[id];
     parent.function=Arc::clone(&target.function);
     parent.vectors=target.vectors.clone();
    }
   }
  }else{
   self.function=Arc::clone(&prepared.function);
   self.vectors=prepared.vectors.clone();
   self.active_body=prepared.targets[prepared.entry].compiled.get()
    .map(|body|(Arc::clone(&prepared.function),Arc::clone(body)));
  }
 }
 pub fn call_depth(&self)->usize{1+self.calls.as_ref().map_or(0,|calls|calls.parents.len())}
 pub(crate) fn in_dynamic_module(&self)->bool{self.calls.as_ref().is_some_and(|calls|calls.dynamic_depth>0)}
 pub(crate) fn unwind_dynamic_fault(&mut self,message:String)->Result<bool,Fault>{
  let Some(calls)=self.calls.as_mut() else{return Ok(false);};
  if calls.dynamic_depth==0{return Ok(false);}
  calls.parents_dirty=true;
  while let Some(parent)=calls.parents.pop(){
   calls.bytes-=parent.memory.as_ref().map_or(0,|memory|memory.live);
   calls.storage_bytes-=register_storage(parent.registers.len());
   let registers=std::mem::replace(&mut self.registers,parent.registers);
   let memory=self.memory.take().expect("metered helper frame");
   calls.current=parent.target;
   calls.recycle(RegisterBuffers{registers,costs:memory.costs});
   self.function=parent.function;
   self.cursor=parent.cursor;
   self.memory=parent.memory;
   self.vectors=parent.vectors;
   if let Some(saved)=parent.saved_module{
    calls.dynamic_depth=calls.dynamic_depth.saturating_sub(1);
    calls.functions=saved.functions;
    calls.targets=saved.targets;
    self.jit=saved.jit;
    let destination=parent.destination.ok_or_else(||invalid("dynamic call missing destination"))?;
    self.write(destination,Value::Err(Box::new(Value::Text(message))))?;
    return Ok(true);
   }
  }
  Ok(false)
 }
 pub(crate) fn helper_storage(&self)->Option<usize>{
  let calls=self.calls.as_ref()?;let id=calls.callee(self.cursor)?;
  Some(register_storage(calls.targets[id].function.kinds.len()))
 }
 pub(crate) fn begin_call(&mut self,name:&str,args:&[Reg],destination:Option<Reg>)->Result<(),Fault>{
  if let Some(id)=self.calls.as_ref().and_then(|calls|calls.callee(self.cursor)){
   return self.begin_helper(id,args,destination);
  }
  if nested::exc_intrinsic_signature(name).is_some(){return self.execute_exc_intrinsic(name,args,destination);}
  if celc_mir::codecs::is_builtin(name){return self.value_builtin(name,args,destination);}
  if let Some(table)=self.function.const_table(name).cloned(){
   return self.execute_value_builtin(&table.signature(),args,destination,|values|{
    let [key]=values else{return Err("const table expects 1 key".into());};
    table.lookup_value(key).cloned().ok_or_else(||"non-exhaustive const table lookup".into())
   });
  }
  if let Some((module,function))=crate::nif::parse_nif_callee(name){
   let available=usize::MAX.saturating_sub(self.managed_memory_bytes()?);
   return self.call_nif(module,function,args,destination,available);
  }
  Err(invalid("helper is not registered at this call site"))
 }
 fn begin_helper(&mut self,id:usize,args:&[Reg],destination:Option<Reg>)->Result<(),Fault>{
  let calls=self.calls.as_ref().expect("verified helper site");
  let target=&calls.targets[id];
  let function=Arc::clone(&target.function);
  let child_vectors=target.vectors.clone();
  let caller=calls.current;
  let mut bytes=calls.bytes.checked_add(self.memory.as_ref().map_or(0,|memory|memory.live))
   .ok_or_else(||invalid("call stack memory overflow"))?;
  let move_mask=self.vectors.as_ref()
   .map_or(0u64,|v|v.call_move_mask(self.cursor.block,self.cursor.next_op));
  // Check the complete child copy before cloning any argument.
  for (i,reg) in args.iter().enumerate(){
   if i>=64||(move_mask&(1u64<<i))==0{
    bytes=bytes.checked_add(self.register_bytes(*reg)?)
     .ok_or_else(||invalid("call stack logical value size overflow"))?;
   }else{
    let _=self.register_bytes(*reg)?;
   }
  }
  if args.len()!=function.parameters.len(){return Err(invalid("helper parameter count mismatch"));}
  // The closed call graph verifies argument types at admission. Move dead
  // arguments directly instead of cloning, and copy live ones into the child.
  // Reuse each caller register's already-tracked logical byte cost instead of
  // re-traversing every argument with `typed_logical_bytes`.
  let buffers=self.calls.as_mut().unwrap().take_buffers(function.kinds.len());
  let (registers,memory)=Self::argument_registers_with_costs(
   &function,
   args.iter().enumerate().map(|(i,reg)|{
    let cost=self.register_bytes(*reg)?;
    let val=if i<64&&(move_mask&(1u64<<i))!=0{self.take_return(*reg)?}else{self.read(*reg)?};
    Ok((val,cost))
   }),
   buffers,
  )?;
  self.cursor.next_op+=1;
  let parent=Parent{
   target:caller,
   function:std::mem::replace(&mut self.function,function),
   registers:std::mem::replace(&mut self.registers,registers),
   cursor:std::mem::replace(&mut self.cursor,Cursor{block:0,next_op:0,entered:false,predecessor:None}),
   memory:self.memory.replace(memory),destination,
   vectors:std::mem::replace(&mut self.vectors,child_vectors),
   saved_module:None,
  };
  let calls=self.calls.as_mut().unwrap();
  calls.current=id;
  calls.bytes+=parent.memory.as_ref().map_or(0,|memory|memory.live);
  calls.storage_bytes+=register_storage(parent.registers.len());
  calls.parents_dirty=true;
  calls.parents.push(parent);Ok(())
 }
 pub(crate) fn begin_dynamic_call(
  &mut self,
  module:&DynamicModule,
  target_id:usize,
  args:DynamicArgs,
  destination:Reg,
  return_adapter:DynamicReturnAdapter,
 )->Result<(),Fault>{
  let calls=self.calls.as_ref().ok_or_else(||invalid("dynamic call requires call stack"))?;
  let target=module.targets.get(target_id).ok_or_else(||invalid("dynamic target out of range"))?;
  let function=Arc::clone(&target.function);
  if args.len()!=function.parameters.len(){return Err(invalid("dynamic target parameter count mismatch"));}
  let child_vectors=target.vectors.clone();
  let caller=calls.current;
  let buffers=self.calls.as_mut().unwrap().take_buffers(function.kinds.len());
  let (registers,memory)=match args{
   DynamicArgs::Small(slots,n)=>Self::argument_registers(&function,slots.into_iter().take(n as usize).map(|v|Ok(v.unwrap())),true,buffers)?,
   DynamicArgs::Heap(vec)=>Self::argument_registers(&function,vec.into_iter().map(Ok),true,buffers)?,
  };
  self.cursor.next_op+=1;
  let calls=self.calls.as_mut().unwrap();
  let prev_functions=std::mem::replace(&mut calls.functions,Arc::clone(&module.functions));
  let prev_targets=std::mem::replace(&mut calls.targets,Arc::clone(&module.targets));
  let prev_jit=self.jit.replace(Arc::clone(&module.jit));
  let parent=Parent{
   target:caller,
   function:std::mem::replace(&mut self.function,function),
   registers:std::mem::replace(&mut self.registers,registers),
   cursor:std::mem::replace(&mut self.cursor,Cursor{block:0,next_op:0,entered:false,predecessor:None}),
   memory:self.memory.replace(memory),
   destination:Some(destination),
   vectors:std::mem::replace(&mut self.vectors,child_vectors),
   saved_module:Some(SavedModule{functions:prev_functions,targets:prev_targets,jit:prev_jit,return_adapter}),
  };
  calls.current=target_id;
  calls.dynamic_depth+=1;
  calls.bytes+=parent.memory.as_ref().map_or(0,|memory|memory.live);
  calls.storage_bytes+=register_storage(parent.registers.len());
  calls.parents_dirty=true;
  calls.parents.push(parent);
  Ok(())
 }
 pub(crate) fn call_nif(&mut self,module:&str,function:&str,args:&[Reg],dest:Option<Reg>,available:usize)->Result<(),Fault>{
  let values=args.iter().map(|&reg|crate::nif::Argument::from_value(self.read_ref(reg)?));
  let limit=available.saturating_sub(if dest.is_some(){std::mem::size_of::<Value>()}else{0});
  let result=crate::nif::invoke_bounded_for_image(Some(self.code.release_id),module,function,values,limit)?;
  match (dest,result){
   (Some(reg),Some(value))=>self.write(reg,value)?,
   (None,None)=>{},
   _=>return Err(invalid("host result does not match its declaration")),
  }
  self.cursor.next_op+=1;Ok(())
 }
 pub(crate) fn value_builtin(&mut self,name:&str,args:&[Reg],destination:Option<Reg>)->Result<(),Fault>{
  if celc_mir::heap_codec::is_builtin(name){
   let prepared=celc_mir::heap_codec::prepared(name).map_err(Fault::InvalidValue)?;
   return self.heap_builtin(&prepared,args,destination);
  }
  use celc_parser::value_builtins::{ValueBuiltin,NAMES};
  let op=ValueBuiltin::from_name(name).ok_or_else(||invalid("unknown value intrinsic"))?;
  // Builtin ABI shapes are fixed. Materialize each signature once, outside the
  // per-row binary packing/decoding path. Heap codecs above have dynamic shapes.
  static SIGNATURES:[OnceLock<Signature>;NAMES.len()]=[const {OnceLock::new()};NAMES.len()];
  let signature=SIGNATURES[op as usize].get_or_init(||nested::value_intrinsic_signature(name).expect("registered value intrinsic"));
  self.execute_value_builtin(signature,args,destination,|values|celc_mir::codecs::execute_builtin(op,values))
 }
 pub(crate) fn heap_builtin(&mut self,prepared:&celc_mir::heap_codec::Prepared,args:&[Reg],destination:Option<Reg>)->Result<(),Fault>{
  self.execute_value_builtin(prepared.signature(),args,destination,|values|prepared.execute_lazy(values))
 }
 pub(super) fn execute_value_builtin(&mut self,signature:&Signature,args:&[Reg],destination:Option<Reg>,
  execute:impl FnOnce(&[&Value])->Result<Value,String>)->Result<(),Fault>{
  let destination=destination.ok_or_else(||invalid("value intrinsic needs a result"))?;
  if signature.result.as_ref()!=self.function.kinds.get(destination.0)||args.len()!=signature.parameters.len(){return Err(invalid("value intrinsic signature mismatch"));}
  let mut inline=[&Value::None;6];
  let overflow;
  let values:&[&Value]=if let Some(slots)=inline.get_mut(..args.len()){
   for (slot,reg) in slots.iter_mut().zip(args){*slot=self.read_ref(*reg)?;}
   slots
  }else{
   overflow=args.iter().map(|reg|self.read_ref(*reg)).collect::<Result<Vec<_>,_>>()?;
   &overflow
  };
  for((value,&reg),shape)in values.iter().zip(args).zip(&signature.parameters){
   if self.function.kinds.get(reg.0)!=Some(shape){
    shape.validate_verified_value(value).map_err(|error|invalid(error.0))?;
   }
  }
  let value=execute(values).map_err(Fault::InvalidValue)?;
  self.write(destination,value)?;self.cursor.next_op+=1;Ok(())
 }
 pub(crate) fn return_ordinary(&mut self,value:Option<Value>)->Result<Option<Completed>,Fault>{
  match (&self.function.signature.result,&value){
   (None,None)=>{},(Some(shape),Some(value))=>shape.validate_verified_value(value).map_err(|error|invalid(error.0))?,
   _=>return Err(invalid("ordinary return does not match its signature")),
  }
  let parent=self.calls.as_mut().and_then(|calls|{
   let parent=calls.parents.pop()?;
   calls.parents_dirty=true;
   calls.bytes-=parent.memory.as_ref().map_or(0,|memory|memory.live);
   calls.storage_bytes-=register_storage(parent.registers.len());Some(parent)
  });
  let Some(parent)=parent else{return Ok(Some(Completed{reply:value,state:Vec::new()}));};
  // Drop child values before installing the caller and its result.
  let registers=std::mem::replace(&mut self.registers,parent.registers);
  let memory=self.memory.take().expect("metered helper frame");
  let calls=self.calls.as_mut().unwrap();
  calls.current=parent.target;
  calls.recycle(RegisterBuffers{registers,costs:memory.costs});
  if let Some(saved)=parent.saved_module{
   calls.dynamic_depth=calls.dynamic_depth.saturating_sub(1);
   calls.functions=saved.functions;
   calls.targets=saved.targets;
   self.jit=saved.jit;
   self.function=parent.function;
   self.cursor=parent.cursor;
   self.memory=parent.memory;self.vectors=parent.vectors;
   let destination=parent.destination.ok_or_else(||invalid("dynamic call missing destination"))?;
   let wrapped=match saved.return_adapter.adapt(value){
    Ok(v)=>Value::Ok(Box::new(v)),
    Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
   };
   self.write(destination,wrapped)?;
   return Ok(None);
  }
  let callee_result=Arc::clone(&self.function);
  self.function=parent.function;
  self.cursor=parent.cursor;
  self.memory=parent.memory;self.vectors=parent.vectors;
  match (parent.destination,value){
   (Some(destination),Some(value))=>{
    // Already validated against callee's `signature.result` above; when the
    // caller's destination has the same shape, store directly without a second
    // recursive `validate_verified_value` walk.
    if self.function.kinds.get(destination.0)==callee_result.signature.result.as_ref(){
     self.store(destination,value)?;
    }else{
     self.write(destination,value)?;
    }
   }
   (None,None)=>{},
   _=>return Err(invalid("helper call/return presence mismatch")),
  }
  Ok(None)
 }
 fn format_active_trace(&self)->String{
  let mut locations=Vec::new();
  if let Some(calls)=&self.calls{
   let p_len=calls.parents.len();
   for parent in calls.parents.iter().skip(p_len.saturating_sub(63)){
    let op=parent.cursor.next_op.saturating_sub(1);
    let loc=parent.function.location(parent.cursor.block,op);
    locations.push(crate::owned_async::FrameLocation{
     function:crate::service_events::clipped(&parent.function.name,512),
     segment:0,waiting_for:None,block:Some(parent.cursor.block),operation:Some(parent.cursor.next_op),
     precision:"continuation",file:parent.function.file.clone(),
     line:loc.map(|l|l.line),column:loc.map(|l|l.column),
    });
   }
  }
  let loc=self.function.location(self.cursor.block,self.cursor.next_op);
  locations.push(crate::owned_async::FrameLocation{
   function:crate::service_events::clipped(&self.function.name,512),
   segment:0,waiting_for:None,block:Some(self.cursor.block),operation:Some(self.cursor.next_op),
   precision:"interpreter",file:self.function.file.clone(),
   line:loc.map(|l|l.line),column:loc.map(|l|l.column),
  });
  crate::owned_async::format_stacktrace(&locations)
 }
 pub(crate) fn execute_exc_intrinsic(&mut self,name:&str,args:&[Reg],destination:Option<Reg>)->Result<(),Fault>{
  use celc_mir::atom::AtomId;
  match name{
   nested::EXC_CLASS_INTRINSIC=>{
    let dest=destination.ok_or_else(||invalid("__cel_exc_class needs destination"))?;
    let atom=self.exc.as_ref().map_or_else(||AtomId::from("error"),|e|e.class);
    self.write(dest,Value::Atom(atom))?;
    self.cursor.next_op+=1;
    Ok(())
   }
   nested::EXC_REASON_INTRINSIC=>{
    let dest=destination.ok_or_else(||invalid("__cel_exc_reason needs destination"))?;
    let atom=self.exc.as_ref().map_or_else(||AtomId::from("badarg"),|e|e.reason);
    self.write(dest,Value::Atom(atom))?;
    self.cursor.next_op+=1;
    Ok(())
   }
   nested::EXC_TRACE_INTRINSIC|nested::EXC_SAVED_TRACE_INTRINSIC=>{
    let dest=destination.ok_or_else(||invalid("__cel_exc_trace needs destination"))?;
    let need_fmt=name==nested::EXC_TRACE_INTRINSIC&&self.exc.as_ref().is_none_or(|e|e.trace.is_empty());
    let fresh=if need_fmt{Some(self.format_active_trace())}else{None};
    let text=if let Some(exc)=&mut self.exc{
     if let Some(tr)=fresh{exc.trace=tr;}
     exc.trace.clone()
    }else{
     fresh.unwrap_or_default()
    };
    self.write(dest,Value::Text(text))?;
    self.cursor.next_op+=1;
    Ok(())
   }
   nested::EXC_RAISE_INTRINSIC=>{
    let [cls_r,rsn_r]=args else{return Err(invalid("__cel_exc_raise expects 2 args"));};
    let Value::Atom(cls)=self.read(*cls_r)? else{return Err(invalid("__cel_exc_raise class must be Atom"));};
    let Value::Atom(rsn)=self.read(*rsn_r)? else{return Err(invalid("__cel_exc_raise reason must be Atom"));};
    let trace=self.format_active_trace();
    self.exc=Some(Box::new(crate::MachineExcState{class:cls,reason:rsn,trace}));
    Err(Fault::Exception{class:cls.as_str().to_owned(),reason:rsn.as_str().to_owned()})
   }
   nested::EXC_RETHROW_INTRINSIC=>{
    let (cls,rsn)=self.exc.as_ref().map_or_else(
     ||(AtomId::from("error"),AtomId::from("badarg")),
     |e|(e.class,e.reason),
    );
    Err(Fault::Exception{class:cls.as_str().to_owned(),reason:rsn.as_str().to_owned()})
   }
   nested::EXC_RETHROW_SAVED_INTRINSIC=>{
    let [cls_r,rsn_r,tr_r]=args else{return Err(invalid("__cel_exc_rethrow_saved expects 3 args"));};
    let Value::Atom(cls)=self.read(*cls_r)? else{return Err(invalid("__cel_exc_rethrow_saved class must be Atom"));};
    let Value::Atom(rsn)=self.read(*rsn_r)? else{return Err(invalid("__cel_exc_rethrow_saved reason must be Atom"));};
    let Value::Text(tr)=self.read(*tr_r)? else{return Err(invalid("__cel_exc_rethrow_saved trace must be String"));};
    self.exc=Some(Box::new(crate::MachineExcState{class:cls,reason:rsn,trace:tr}));
    Err(Fault::Exception{class:cls.as_str().to_owned(),reason:rsn.as_str().to_owned()})
   }
   _=>Err(invalid(format!("unknown exception intrinsic {name}"))),
  }
 }
 pub(crate) fn classify_catchable_fault(fault:&Fault)->Option<(&'static str,&'static str)>{
  match fault{
   Fault::Arithmetic=>Some(("error","badarith")),
   Fault::WrongVariant=>Some(("error","case_clause")),
   Fault::ExplicitTrap=>Some(("error","assert")),
   Fault::DepthExceeded=>Some(("error","system_limit")),
   Fault::InvalidValue(msg)=>{
    if msg.contains("out of bounds")||msg.contains("sequence index"){
     Some(("error","bounds"))
    }else{
     Some(("error","badarg"))
    }
   }
   Fault::Exception{..}=>Some(("", "")),
   Fault::InvalidPlan(_)|Fault::Cancelled|Fault::DeadlineExceeded
    |Fault::AlreadyFinished|Fault::MemoryExceeded|Fault::OutputExceeded=>None,
  }
 }
 pub(crate) fn try_catch_fault(&mut self,fault:&Fault,already_popped:bool)->Result<bool,Fault>{
  use celc_mir::atom::AtomId;
  let Some((static_cls,static_rsn))=Self::classify_catchable_fault(fault) else{
   return Ok(false);
  };
  // Check whether any active frame before a dynamic-module boundary has a fault_target!
  let mut target_pop_count=None;
  if self.function.blocks.get(self.cursor.block).and_then(|b|b.fault_target).is_some()
   &&(!matches!(fault,Fault::DepthExceeded)||already_popped)
  {
   target_pop_count=Some(0usize);
  }
  if target_pop_count.is_none(){
   if let Some(calls)=&self.calls{
    for (rev_i,parent) in calls.parents.iter().rev().enumerate(){
     // parent.cursor.next_op was incremented by 1 in begin_helper before pushing parent.
     if parent.function.blocks.get(parent.cursor.block).and_then(|b|b.fault_target).is_some(){
      target_pop_count=Some(rev_i+1);
      break;
     }
     if parent.saved_module.is_some(){
      break;
     }
    }
   }
  }
  let Some(pops)=target_pop_count else{return Ok(false);};
  let (cls_atom,rsn_atom)=if let Fault::Exception{class,reason}=fault{
   let ca=AtomId::try_intern(class).map_err(|_|Fault::MemoryExceeded)?;
   let ra=AtomId::try_intern(reason).map_err(|_|Fault::MemoryExceeded)?;
   (ca,ra)
  }else{
   (AtomId::from(static_cls),AtomId::from(static_rsn))
  };
  let keep_existing_trace=matches!(fault,Fault::Exception{..})
   &&self.exc.as_ref().is_some_and(|e|e.class==cls_atom&&e.reason==rsn_atom&&!e.trace.is_empty());
  let trace=if keep_existing_trace{
   self.exc.as_ref().unwrap().trace.clone()
  }else{
   self.format_active_trace()
  };
  self.exc=Some(Box::new(crate::MachineExcState{class:cls_atom,reason:rsn_atom,trace}));
  if pops>0{
   let calls=self.calls.as_mut().expect("verified call stack");
   calls.parents_dirty=true;
   for _ in 0..pops{
    let parent=calls.parents.pop().expect("verified parent frame");
    calls.bytes-=parent.memory.as_ref().map_or(0,|memory|memory.live);
    calls.storage_bytes-=register_storage(parent.registers.len());
    let registers=std::mem::replace(&mut self.registers,parent.registers);
    let memory=self.memory.take().expect("metered helper frame");
    calls.current=parent.target;
    calls.recycle(RegisterBuffers{registers,costs:memory.costs});
    self.function=parent.function;
    self.cursor=parent.cursor;
    self.memory=parent.memory;
    self.vectors=parent.vectors;
   }
   self.active_body=None;
  }
  let ft=self.function.blocks[self.cursor.block].fault_target.expect("verified fault_target");
  self.jump(ft.0)?;
  Ok(true)
 }
}

#[cfg(test)]
mod admission_tests {
 use super::*;
 #[test]
 fn preparation_accepts_large_register_layouts_without_artificial_cap(){
  let ast=celc_parser::parse("entry(value:i64):i64 -> return value.").unwrap();
  let mut functions=nested::lower_with_captures(&ast,&HashMap::new()).unwrap();
  let mut body=functions.remove(0);let first=body.kinds.len();body.kinds.resize(2049,celc_mir::sum_layout::ValueShape::I64);
  for index in first..body.kinds.len(){body.blocks[0].operations.push(Op::Const{dest:Reg(index),value:Value::I64(0)});}
  let function=Arc::new(body);let signatures=HashMap::from([(function.name.clone(),function.signature.clone())]);
  nested::verify(&function,&signatures).unwrap();
  let functions=Arc::new(HashMap::from([(function.name.clone(),Arc::clone(&function))]));
  assert!(Machine::prepare_functions(function,functions,false).is_ok());
 }
}

/// Packed 8-byte call-stack frame cursor metadata:
/// `[entered:1 | dest_p1:12 | pred_p1:12 | next_op:15 | block:12 | target_id:12]`.
#[derive(Clone, Copy, Default)]
pub(crate) struct CompactFrameMeta {
    packed: u64,
}

impl CompactFrameMeta {
    #[inline]
    pub(crate) fn encode(
        target_id: usize,
        block: usize,
        next_op: usize,
        pred_plus_one: usize,
        dest_plus_one: usize,
        entered: bool,
    ) -> Option<Self> {
        if target_id >= 4096
            || block >= 4096
            || next_op >= 32768
            || pred_plus_one >= 4096
            || dest_plus_one >= 4096
        {
            return None;
        }
        let packed = (target_id as u64)
            | ((block as u64) << 12)
            | ((next_op as u64) << 24)
            | ((pred_plus_one as u64) << 39)
            | ((dest_plus_one as u64) << 51)
            | ((u64::from(entered)) << 63);
        Some(Self { packed })
    }

    #[inline]
    pub(crate) fn target_id(self) -> usize {
        (self.packed & 0xFFF) as usize
    }

    #[inline]
    pub(crate) fn block(self) -> usize {
        ((self.packed >> 12) & 0xFFF) as usize
    }

    #[inline]
    pub(crate) fn next_op(self) -> usize {
        ((self.packed >> 24) & 0x7FFF) as usize
    }

    #[inline]
    pub(crate) fn pred_plus_one(self) -> usize {
        ((self.packed >> 39) & 0xFFF) as usize
    }

    #[inline]
    pub(crate) fn dest_plus_one(self) -> usize {
        ((self.packed >> 51) & 0xFFF) as usize
    }

    #[inline]
    pub(crate) fn entered(self) -> bool {
        (self.packed >> 63) != 0
    }
}

type HydratedFrameParts = (
    usize,
    Arc<Function>,
    Vec<Option<Value>>,
    RegisterBudget,
    Option<Arc<celc_mir::vector_liveness::VectorPlan>>,
);

pub(crate) struct DehydratedMachine {
    pub(crate) frames_inline: [CompactFrameMeta; 2],
    pub(crate) frame_count: u8,
    pub(crate) frames_overflow: Vec<CompactFrameMeta>,
    pub(crate) live_regs: Vec<(u8, u16, Value)>,
}

struct FunctionLiveness {
    words_per_set: usize,
    phi_ends: Vec<usize>,
    live_out: Vec<u64>,
}

impl FunctionLiveness {
    fn compute(func: &Function) -> Self {
        use celc_mir::nested::{defined_register_iter, operand_iter, Exit};
        let n_regs = func.kinds.len();
        let w = n_regs.div_ceil(64).max(1);
        let n_blocks = func.blocks.len();
        let mut phi_ends = Vec::with_capacity(n_blocks);
        let mut phi_defs = vec![0u64; n_blocks * w];
        for (bi, blk) in func.blocks.iter().enumerate() {
            let mut pe = 0usize;
            while pe < blk.operations.len() && matches!(blk.operations[pe], Op::Phi { .. }) {
                if let Op::Phi { dest, .. } = &blk.operations[pe] {
                    phi_defs[bi * w + (dest.0 / 64)] |= 1u64 << (dest.0 % 64);
                }
                pe += 1;
            }
            phi_ends.push(pe);
        }

        let mut live_after_phis = vec![0u64; n_blocks * w];
        let mut live_out = vec![0u64; n_blocks * w];
        let mut scratch = vec![0u64; w];
        let mut changed = true;
        while changed {
            changed = false;
            for bi in (0..n_blocks).rev() {
                let blk = &func.blocks[bi];
                let out_slice = &mut live_out[bi * w..(bi + 1) * w];
                out_slice.fill(0);
                let mark = |r: Reg, dst: &mut [u64]| {
                    if r.0 < n_regs {
                        dst[r.0 / 64] |= 1u64 << (r.0 % 64);
                    }
                };
                match blk.exit.as_ref() {
                    Some(Exit::Return(r)) => mark(*r, out_slice),
                    Some(Exit::ReturnCaptured { reply, values }) => {
                        if let Some(r) = reply {
                            mark(*r, out_slice);
                        }
                        for r in values {
                            mark(*r, out_slice);
                        }
                    }
                    Some(Exit::Branch { condition, yes, no }) => {
                        mark(*condition, out_slice);
                        for &succ in &[yes.0, no.0] {
                            if succ < n_blocks {
                                for k in 0..w {
                                    out_slice[k] |= live_after_phis[succ * w + k] & !phi_defs[succ * w + k];
                                }
                                for op in &func.blocks[succ].operations[..phi_ends[succ]] {
                                    if let Op::Phi { sources, .. } = op {
                                        for &(pred_b, src_r) in sources {
                                            if pred_b.0 == bi && src_r.0 < n_regs {
                                                out_slice[src_r.0 / 64] |= 1u64 << (src_r.0 % 64);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(Exit::Jump(succ_b)) => {
                        let succ = succ_b.0;
                        if succ < n_blocks {
                            for k in 0..w {
                                out_slice[k] |= live_after_phis[succ * w + k] & !phi_defs[succ * w + k];
                            }
                            for op in &func.blocks[succ].operations[..phi_ends[succ]] {
                                if let Op::Phi { sources, .. } = op {
                                    for &(pred_b, src_r) in sources {
                                        if pred_b.0 == bi && src_r.0 < n_regs {
                                            out_slice[src_r.0 / 64] |= 1u64 << (src_r.0 % 64);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(Exit::ReturnUnit | Exit::Trap) | None => {}
                }
                if let Some(ft) = blk.fault_target {
                    let succ = ft.0;
                    if succ < n_blocks {
                        for k in 0..w {
                            out_slice[k] |= live_after_phis[succ * w + k] & !phi_defs[succ * w + k];
                        }
                        for op in &func.blocks[succ].operations[..phi_ends[succ]] {
                            if let Op::Phi { sources, .. } = op {
                                for &(pred_b, src_r) in sources {
                                    if pred_b.0 == bi && src_r.0 < n_regs {
                                        out_slice[src_r.0 / 64] |= 1u64 << (src_r.0 % 64);
                                    }
                                }
                            }
                        }
                    }
                }

                scratch.copy_from_slice(out_slice);
                let pe = phi_ends[bi];
                for op in blk.operations[pe..].iter().rev() {
                    for d in defined_register_iter(op) {
                        if d.0 < n_regs {
                            scratch[d.0 / 64] &= !(1u64 << (d.0 % 64));
                        }
                    }
                    for u in operand_iter(op) {
                        if u.0 < n_regs {
                            scratch[u.0 / 64] |= 1u64 << (u.0 % 64);
                        }
                    }
                }
                let lap = &mut live_after_phis[bi * w..(bi + 1) * w];
                if lap != scratch.as_slice() {
                    lap.copy_from_slice(&scratch);
                    changed = true;
                }
            }
        }
        Self {
            words_per_set: w,
            phi_ends,
            live_out,
        }
    }

    fn live_mask_at(&self, func: &Function, block: usize, start_pc: usize, entered: bool, overwrite_dest: Option<Reg>) -> Vec<u64> {
        use celc_mir::nested::{defined_register_iter, operand_iter};
        let w = self.words_per_set;
        let n_regs = func.kinds.len();
        if block >= func.blocks.len() {
            return vec![u64::MAX; w];
        }
        let blk = &func.blocks[block];
        let mut mask = self.live_out[block * w..(block + 1) * w].to_vec();
        let floor_pc = if entered {
            start_pc.max(self.phi_ends[block])
        } else {
            start_pc
        };
        if floor_pc < blk.operations.len() {
            for op in blk.operations[floor_pc..].iter().rev() {
                for d in defined_register_iter(op) {
                    if d.0 < n_regs {
                        mask[d.0 / 64] &= !(1u64 << (d.0 % 64));
                    }
                }
                for u in operand_iter(op) {
                    if u.0 < n_regs {
                        mask[u.0 / 64] |= 1u64 << (u.0 % 64);
                    }
                }
            }
        }
        if let Some(d) = overwrite_dest {
            if d.0 < n_regs {
                mask[d.0 / 64] &= !(1u64 << (d.0 % 64));
            }
        }
        mask
    }
}

impl Machine {
    pub(crate) fn try_dehydrate_sparse(
        &mut self,
        prepared: &Prepared,
        inline_dest: Option<Reg>,
    ) -> Option<(DehydratedMachine, RegisterBuffers)> {
        if self.terminal || self.in_dynamic_module() {
            return None;
        }
        let parent_len = self.calls.as_ref().map_or(0, |c| c.parents.len());
        let total_frames = parent_len + 1;
        if total_frames > 64 {
            return None;
        }
        let encode_meta = |target_id: usize, cur: Cursor, dest: Option<Reg>| -> Option<CompactFrameMeta> {
            let pred_p1 = match cur.predecessor {
                None => 0usize,
                Some(p) => p.checked_add(1)?,
            };
            let dest_p1 = match dest {
                None => 0usize,
                Some(r) => r.0.checked_add(1)?,
            };
            CompactFrameMeta::encode(
                target_id,
                cur.block,
                cur.next_op,
                pred_p1,
                dest_p1,
                cur.entered,
            )
        };

        let leaf_target_id = self.calls.as_ref().map_or(prepared.entry, |c| c.current);
        let mut frames_inline = [CompactFrameMeta::default(); 2];
        let mut frames_overflow = Vec::new();
        if let Some(calls) = &self.calls {
            for (idx, p) in calls.parents.iter().enumerate() {
                if p.saved_module.is_some() {
                    return None;
                }
                let meta = encode_meta(p.target, p.cursor, p.destination)?;
                if total_frames <= 2 {
                    frames_inline[idx] = meta;
                } else {
                    frames_overflow.push(meta);
                }
            }
        }
        let leaf_meta = encode_meta(leaf_target_id, self.cursor, inline_dest)?;
        if total_frames <= 2 {
            frames_inline[parent_len] = leaf_meta;
        } else {
            frames_overflow.push(leaf_meta);
        }

        let mut live_regs: Vec<(u8, u16, Value)> = Vec::new();
        if let Some(calls) = &mut self.calls {
            for (idx, mut p) in calls.parents.drain(..).enumerate() {
                let target = &prepared.targets[p.target];
                let lv = target.liveness.get_or_init(|| FunctionLiveness::compute(&target.function));
                let mask = lv.live_mask_at(
                    &target.function,
                    p.cursor.block,
                    p.cursor.next_op,
                    p.cursor.entered,
                    p.destination,
                );
                for (ri, slot) in p.registers.iter_mut().enumerate() {
                    if let Some(val) = slot.take() {
                        if (mask[ri / 64] & (1u64 << (ri % 64))) != 0 {
                            live_regs.push((idx as u8, ri as u16, val));
                        } else {
                            celc_mir::sum_layout::drop_value_iterative(val);
                        }
                    }
                }
                let costs = p.memory.map_or_else(Vec::new, |m| m.costs);
                RegisterBuffers {
                    registers: p.registers,
                    costs,
                }
                .recycle();
            }
            for buf in calls.spare.drain(..) {
                buf.recycle();
            }
            calls.spare_bytes = 0;
            calls.bytes = 0;
            calls.storage_bytes = 0;
        }

        let leaf_target = &prepared.targets[leaf_target_id];
        let leaf_lv = leaf_target
            .liveness
            .get_or_init(|| FunctionLiveness::compute(&leaf_target.function));
        let leaf_mask = leaf_lv.live_mask_at(
            &leaf_target.function,
            self.cursor.block,
            self.cursor.next_op.saturating_add(1),
            self.cursor.entered,
            inline_dest,
        );
        for (ri, slot) in self.registers.iter_mut().enumerate() {
            if let Some(val) = slot.take() {
                if (leaf_mask[ri / 64] & (1u64 << (ri % 64))) != 0 {
                    live_regs.push((parent_len as u8, ri as u16, val));
                } else {
                    celc_mir::sum_layout::drop_value_iterative(val);
                }
            }
        }
        let leaf_buffers = self.take_buffers();
        Some((
            DehydratedMachine {
                frames_inline,
                frame_count: total_frames as u8,
                frames_overflow,
                live_regs,
            },
            leaf_buffers,
        ))
    }

    pub(crate) fn rehydrate_sparse(
        code: Arc<CodeImage>,
        prepared: &Prepared,
        dehydrated: DehydratedMachine,
        buffers: RegisterBuffers,
    ) -> Result<(Self, Option<Reg>, usize), Fault> {
        let count = dehydrated.frame_count as usize;
        if count == 0 {
            return Err(invalid("empty dehydrated frame stack"));
        }
        let meta_at = |i: usize| -> CompactFrameMeta {
            if count <= 2 {
                dehydrated.frames_inline[i]
            } else {
                dehydrated.frames_overflow[i]
            }
        };
        let decode_cursor = |m: CompactFrameMeta| -> Cursor {
            let pred_p1 = m.pred_plus_one();
            Cursor {
                block: m.block(),
                next_op: m.next_op(),
                entered: m.entered(),
                predecessor: if pred_p1 == 0 {
                    None
                } else {
                    Some(pred_p1 - 1)
                },
            }
        };
        let decode_dest = |m: CompactFrameMeta| -> Option<Reg> {
            let dest_p1 = m.dest_plus_one();
            if dest_p1 == 0 {
                None
            } else {
                Some(Reg(dest_p1 - 1))
            }
        };

        let mut frame_regs: Vec<Vec<(u16, Value)>> = (0..count).map(|_| Vec::new()).collect();
        for (fi, ri, val) in dehydrated.live_regs {
            if let Some(bucket) = frame_regs.get_mut(fi as usize) {
                bucket.push((ri, val));
            }
        }

        let build_frame = |m: CompactFrameMeta,
                           vals: Vec<(u16, Value)>,
                           buf: RegisterBuffers|
         -> Result<HydratedFrameParts, Fault> {
            let tid = m.target_id();
            let target = prepared.targets.get(tid).ok_or_else(|| invalid("dehydrated target out of range"))?;
            let func = Arc::clone(&target.function);
            let n_slots = func.kinds.len();
            let RegisterBuffers { mut registers, mut costs } = buf.acquire(n_slots);
            registers.clear();
            registers.resize_with(n_slots, || None);
            costs.clear();
            costs.resize(n_slots, 0);
            let mut live = 0usize;
            for (ri, val) in vals {
                let idx = ri as usize;
                let shape = func.kinds.get(idx).ok_or_else(|| invalid("dehydrated reg out of range"))?;
                let cost = crate::eval::typed_logical_bytes(&val, shape)?;
                live = live.saturating_add(cost);
                costs[idx] = cost;
                registers[idx] = Some(val);
            }
            Ok((
                tid,
                func,
                registers,
                RegisterBudget {
                    costs,
                    live,
                    views: None,
                },
                target.vectors.clone(),
            ))
        };

        let mut parents = Vec::with_capacity(count.saturating_sub(1));
        let mut parent_live_bytes = 0usize;
        let mut parent_storage_bytes = 0usize;
        let mut regs_iter = frame_regs.into_iter();
        for i in 0..(count - 1) {
            let m = meta_at(i);
            let vals = regs_iter.next().unwrap_or_default();
            let (tid, func, registers, budget, vectors) =
                build_frame(m, vals, RegisterBuffers::default())?;
            parent_live_bytes = parent_live_bytes.saturating_add(budget.live);
            parent_storage_bytes =
                parent_storage_bytes.saturating_add(register_storage(registers.len()));
            parents.push(Parent {
                target: tid,
                function: func,
                registers,
                cursor: decode_cursor(m),
                memory: Some(budget),
                destination: decode_dest(m),
                vectors,
                saved_module: None,
            });
        }

        let leaf_m = meta_at(count - 1);
        let leaf_vals = regs_iter.next().unwrap_or_default();
        let (leaf_tid, leaf_func, leaf_registers, leaf_budget, leaf_vectors) =
            build_frame(leaf_m, leaf_vals, buffers)?;
        let active_body = prepared.targets[leaf_tid]
            .compiled
            .get()
            .map(|b| (Arc::clone(&leaf_func), Arc::clone(b)));
        let calls = if prepared.needs_calls {
            Some(State {
                functions: Arc::clone(&prepared.functions),
                targets: prepared.targets.clone(),
                current: leaf_tid,
                spare: Vec::new(),
                spare_bytes: 0,
                parents,
                bytes: parent_live_bytes,
                storage_bytes: parent_storage_bytes,
                dynamic_depth: 0,
                parents_dirty: count > 1,
            })
        } else {
            None
        };
        let machine = Self {
            code,
            function: leaf_func,
            registers: leaf_registers,
            cursor: decode_cursor(leaf_m),
            terminal: false,
            memory: Some(leaf_budget),
            calls,
            vectors: leaf_vectors,
            jit: Some(Arc::clone(&prepared.jit)),
            active_body,
            exc: None,
        };
        Ok((machine, decode_dest(leaf_m), leaf_tid))
    }

    pub(crate) fn scrub_mounted_for_pool(&mut self, clean_leaf: &mut bool) {
        if !*clean_leaf {
            for slot in &mut self.registers {
                if let Some(val) = slot.take() {
                    celc_mir::sum_layout::drop_value_iterative(val);
                }
            }
            if let Some(mem) = &mut self.memory {
                mem.costs.fill(0);
                mem.live = 0;
                if let Some(vc) = &mut mem.views {
                    vc.clear();
                }
            }
            *clean_leaf = true;
        }
        if let Some(calls) = &mut self.calls {
            if calls.dynamic_depth > 0 {
                calls.clear();
            } else if calls.parents_dirty {
                for p in &mut calls.parents {
                    for slot in &mut p.registers {
                        if let Some(val) = slot.take() {
                            celc_mir::sum_layout::drop_value_iterative(val);
                        }
                    }
                    if let Some(mem) = &mut p.memory {
                        mem.costs.fill(0);
                        mem.live = 0;
                        if let Some(vc) = &mut mem.views {
                            vc.clear();
                        }
                    }
                }
                calls.bytes = 0;
                calls.parents_dirty = false;
            }
        }
        self.terminal = false;
    }

    pub(crate) fn reset_single_arg_prepared_in_place(
        &mut self,
        code: &Arc<CodeImage>,
        prepared: &Prepared,
        arg0: Value,
        clean_leaf: &mut bool,
    ) -> Result<usize, Fault> {
        if prepared.function.parameters.len() != 1 {
            return Err(Fault::InvalidValue("expected 1-arg spawned entry".into()));
        }
        self.scrub_mounted_for_pool(clean_leaf);
        if !Arc::ptr_eq(&self.code, code) {
            self.code = Arc::clone(code);
        }
        if self.jit.as_ref().is_none_or(|j| !Arc::ptr_eq(j, &prepared.jit)) {
            self.jit = Some(Arc::clone(&prepared.jit));
        }
        let regs_len = prepared.function.kinds.len();
        if !Arc::ptr_eq(&self.function, &prepared.function) || self.registers.len() != regs_len {
            self.function = Arc::clone(&prepared.function);
            self.vectors = prepared.vectors.clone();
            self.active_body = prepared.targets[prepared.entry]
                .compiled
                .get()
                .map(|b| (Arc::clone(&prepared.function), Arc::clone(b)));
            self.registers.resize_with(regs_len, || None);
            self.registers.truncate(regs_len);
            if let Some(mem) = &mut self.memory {
                mem.costs.resize(regs_len, 0);
                mem.costs.truncate(regs_len);
                mem.views = None;
            } else {
                self.memory = Some(RegisterBudget {
                    costs: vec![0; regs_len],
                    live: 0,
                    views: None,
                });
            }
        }
        if prepared.needs_calls {
            match &mut self.calls {
                Some(calls) => {
                    if !calls.parents.is_empty() {
                        calls.clear();
                    }
                    if !Arc::ptr_eq(&calls.targets, &prepared.targets) {
                        calls.functions = Arc::clone(&prepared.functions);
                        calls.targets = prepared.targets.clone();
                    }
                    calls.current = prepared.entry;
                    calls.bytes = 0;
                    calls.storage_bytes = 0;
                    calls.parents_dirty = false;
                }
                None => {
                    self.calls = Some(State {
                        functions: Arc::clone(&prepared.functions),
                        targets: prepared.targets.clone(),
                        current: prepared.entry,
                        parents: Vec::new(),
                        spare: Vec::new(),
                        spare_bytes: 0,
                        bytes: 0,
                        storage_bytes: 0,
                        dynamic_depth: 0,
                        parents_dirty: false,
                    });
                }
            }
        } else {
            self.calls = None;
        }
        let r0 = prepared.function.parameters[0];
        let cost = crate::eval::typed_logical_bytes(&arg0, &prepared.function.kinds[r0.0])?;
        if let Some(mem) = &mut self.memory {
            mem.costs[r0.0] = cost;
            mem.live = cost;
        }
        self.registers[r0.0] = Some(arg0);
        *clean_leaf = false;
        self.cursor = Cursor {
            block: 0,
            next_op: 0,
            entered: false,
            predecessor: None,
        };
        self.terminal = false;
        Ok(cost)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn mount_sparse_in_place<F>(
        &mut self,
        code: &Arc<CodeImage>,
        prepared: &Prepared,
        frames_inline: &[CompactFrameMeta; 2],
        frame_count: u8,
        frames_overflow: &[CompactFrameMeta],
        clean_leaf: &mut bool,
        load_regs: F,
    ) -> Result<Option<Reg>, Fault>
    where
        F: FnOnce(&mut dyn FnMut(u8, u16, Value) -> Result<(), Fault>) -> Result<(), Fault>,
    {
        let count = frame_count as usize;
        if count == 0 {
            return Err(invalid("empty dehydrated frame stack"));
        }
        self.scrub_mounted_for_pool(clean_leaf);
        if !Arc::ptr_eq(&self.code, code) {
            self.code = Arc::clone(code);
        }
        if self.jit.as_ref().is_none_or(|j| !Arc::ptr_eq(j, &prepared.jit)) {
            self.jit = Some(Arc::clone(&prepared.jit));
        }

        let meta_at = |i: usize| -> CompactFrameMeta {
            if count <= 2 {
                frames_inline[i]
            } else {
                frames_overflow[i]
            }
        };
        let decode_cursor = |m: CompactFrameMeta| -> Cursor {
            let pred_p1 = m.pred_plus_one();
            Cursor {
                block: m.block(),
                next_op: m.next_op(),
                entered: m.entered(),
                predecessor: if pred_p1 == 0 { None } else { Some(pred_p1 - 1) },
            }
        };
        let decode_dest = |m: CompactFrameMeta| -> Option<Reg> {
            let dest_p1 = m.dest_plus_one();
            if dest_p1 == 0 { None } else { Some(Reg(dest_p1 - 1)) }
        };

        let parent_count = count - 1;
        let leaf_m = meta_at(parent_count);
        let leaf_tid = leaf_m.target_id();
        let leaf_target = prepared
            .targets
            .get(leaf_tid)
            .ok_or_else(|| invalid("dehydrated target out of range"))?;
        let leaf_slots = leaf_target.function.kinds.len();
        if !Arc::ptr_eq(&self.function, &leaf_target.function) || self.registers.len() != leaf_slots {
            self.function = Arc::clone(&leaf_target.function);
            self.vectors = leaf_target.vectors.clone();
            self.active_body = leaf_target
                .compiled
                .get()
                .map(|b| (Arc::clone(&leaf_target.function), Arc::clone(b)));
            self.registers.resize_with(leaf_slots, || None);
            self.registers.truncate(leaf_slots);
            if let Some(mem) = &mut self.memory {
                mem.costs.resize(leaf_slots, 0);
                mem.costs.truncate(leaf_slots);
                mem.views = None;
            } else {
                self.memory = Some(RegisterBudget {
                    costs: vec![0; leaf_slots],
                    live: 0,
                    views: None,
                });
            }
        }
        self.cursor = decode_cursor(leaf_m);
        self.terminal = false;
        *clean_leaf = false;

        if prepared.needs_calls {
            if self.calls.is_none() {
                self.calls = Some(State {
                    functions: Arc::clone(&prepared.functions),
                    targets: prepared.targets.clone(),
                    current: leaf_tid,
                    spare: Vec::new(),
                    spare_bytes: 0,
                    parents: Vec::new(),
                    bytes: 0,
                    storage_bytes: 0,
                    dynamic_depth: 0,
                    parents_dirty: false,
                });
            }
            let calls = self.calls.as_mut().unwrap();
            let targets_match = Arc::ptr_eq(&calls.targets, &prepared.targets);
            if !targets_match {
                calls.clear();
                calls.functions = Arc::clone(&prepared.functions);
                calls.targets = prepared.targets.clone();
            }
            calls.current = leaf_tid;
            let same_parents = targets_match
                && calls.parents.len() == parent_count
                && (0..parent_count).all(|i| {
                    calls.parents[i].target == meta_at(i).target_id()
                        && calls.parents[i].saved_module.is_none()
                });
            if same_parents {
                for (i, parent) in calls.parents.iter_mut().enumerate().take(parent_count) {
                    let m = meta_at(i);
                    parent.cursor = decode_cursor(m);
                    parent.destination = decode_dest(m);
                }
            } else {
                calls.clear();
                let mut storage_bytes = 0usize;
                for i in 0..parent_count {
                    let m = meta_at(i);
                    let tid = m.target_id();
                    let pt = prepared
                        .targets
                        .get(tid)
                        .ok_or_else(|| invalid("dehydrated parent target out of range"))?;
                    let n_slots = pt.function.kinds.len();
                    let RegisterBuffers {
                        mut registers,
                        mut costs,
                    } = RegisterBuffers::default().acquire(n_slots);
                    registers.clear();
                    registers.resize_with(n_slots, || None);
                    costs.clear();
                    costs.resize(n_slots, 0);
                    storage_bytes = storage_bytes.saturating_add(register_storage(n_slots));
                    calls.parents.push(Parent {
                        target: tid,
                        function: Arc::clone(&pt.function),
                        registers,
                        cursor: decode_cursor(m),
                        memory: Some(RegisterBudget {
                            costs,
                            live: 0,
                            views: None,
                        }),
                        destination: decode_dest(m),
                        vectors: pt.vectors.clone(),
                        saved_module: None,
                    });
                }
                calls.storage_bytes = storage_bytes;
                calls.bytes = 0;
                calls.parents_dirty = false;
            }
        } else {
            if parent_count > 0 {
                return Err(invalid("unexpected parent frames without call graph"));
            }
            self.calls = None;
        }

        let parent_count_u8 = parent_count as u8;
        let mut insert_one = |fi: u8, ri: u16, val: Value| -> Result<(), Fault> {
            let idx = ri as usize;
            if fi == parent_count_u8 {
                let shape = self
                    .function
                    .kinds
                    .get(idx)
                    .ok_or_else(|| invalid("dehydrated leaf reg out of range"))?;
                let cost = crate::eval::typed_logical_bytes(&val, shape)?;
                if let Some(mem) = &mut self.memory {
                    mem.costs[idx] = cost;
                    mem.live = mem.live.saturating_add(cost);
                }
                self.registers[idx] = Some(val);
            } else {
                let calls = self
                    .calls
                    .as_mut()
                    .ok_or_else(|| invalid("missing parent call state"))?;
                let p = calls
                    .parents
                    .get_mut(fi as usize)
                    .ok_or_else(|| invalid("dehydrated frame index out of range"))?;
                let shape = p
                    .function
                    .kinds
                    .get(idx)
                    .ok_or_else(|| invalid("dehydrated parent reg out of range"))?;
                let cost = crate::eval::typed_logical_bytes(&val, shape)?;
                if let Some(mem) = &mut p.memory {
                    mem.costs[idx] = cost;
                    mem.live = mem.live.saturating_add(cost);
                }
                calls.bytes = calls.bytes.saturating_add(cost);
                calls.parents_dirty = true;
                p.registers[idx] = Some(val);
            }
            Ok(())
        };
        load_regs(&mut insert_one)?;
        Ok(decode_dest(leaf_m))
    }

    pub(crate) fn extract_sparse_in_place<F>(
        &mut self,
        prepared: &Prepared,
        inline_dest: Option<Reg>,
        frames_inline: &mut [CompactFrameMeta; 2],
        frames_overflow: &mut Vec<CompactFrameMeta>,
        clean_leaf: &mut bool,
        mut emit_reg: F,
    ) -> Option<u8>
    where
        F: FnMut(u8, u16, Value),
    {
        if self.terminal || self.in_dynamic_module() {
            return None;
        }
        let parent_len = self.calls.as_ref().map_or(0, |c| c.parents.len());
        let total_frames = parent_len + 1;
        if total_frames > 64 {
            return None;
        }
        let encode_meta =
            |target_id: usize, cur: Cursor, dest: Option<Reg>| -> Option<CompactFrameMeta> {
                let pred_p1 = match cur.predecessor {
                    None => 0usize,
                    Some(p) => p.checked_add(1)?,
                };
                let dest_p1 = match dest {
                    None => 0usize,
                    Some(r) => r.0.checked_add(1)?,
                };
                CompactFrameMeta::encode(
                    target_id,
                    cur.block,
                    cur.next_op,
                    pred_p1,
                    dest_p1,
                    cur.entered,
                )
            };

        let leaf_target_id = self.calls.as_ref().map_or(prepared.entry, |c| c.current);
        frames_overflow.clear();
        if let Some(calls) = &self.calls {
            for (idx, p) in calls.parents.iter().enumerate() {
                if p.saved_module.is_some() {
                    return None;
                }
                let meta = encode_meta(p.target, p.cursor, p.destination)?;
                if total_frames <= 2 {
                    frames_inline[idx] = meta;
                } else {
                    frames_overflow.push(meta);
                }
            }
        }
        let leaf_meta = encode_meta(leaf_target_id, self.cursor, inline_dest)?;
        if total_frames <= 2 {
            frames_inline[parent_len] = leaf_meta;
        } else {
            frames_overflow.push(leaf_meta);
        }

        if let Some(calls) = &mut self.calls {
            if calls.parents_dirty {
                for (idx, p) in calls.parents.iter_mut().enumerate() {
                    let target = &prepared.targets[p.target];
                    let lv = target
                        .liveness
                        .get_or_init(|| FunctionLiveness::compute(&target.function));
                    let mask = lv.live_mask_at(
                        &target.function,
                        p.cursor.block,
                        p.cursor.next_op,
                        p.cursor.entered,
                        p.destination,
                    );
                    for (ri, slot) in p.registers.iter_mut().enumerate() {
                        if let Some(val) = slot.take() {
                            if (mask[ri / 64] & (1u64 << (ri % 64))) != 0 {
                                emit_reg(idx as u8, ri as u16, val);
                            } else {
                                celc_mir::sum_layout::drop_value_iterative(val);
                            }
                        }
                    }
                    if let Some(mem) = &mut p.memory {
                        mem.costs.fill(0);
                        mem.live = 0;
                        if let Some(vc) = &mut mem.views {
                            vc.clear();
                        }
                    }
                }
                calls.bytes = 0;
                calls.parents_dirty = false;
            }
        }

        let leaf_target = &prepared.targets[leaf_target_id];
        let leaf_lv = leaf_target
            .liveness
            .get_or_init(|| FunctionLiveness::compute(&leaf_target.function));
        let leaf_mask = leaf_lv.live_mask_at(
            &leaf_target.function,
            self.cursor.block,
            self.cursor.next_op.saturating_add(1),
            self.cursor.entered,
            inline_dest,
        );
        for (ri, slot) in self.registers.iter_mut().enumerate() {
            if let Some(val) = slot.take() {
                if (leaf_mask[ri / 64] & (1u64 << (ri % 64))) != 0 {
                    emit_reg(parent_len as u8, ri as u16, val);
                } else {
                    celc_mir::sum_layout::drop_value_iterative(val);
                }
            }
        }
        if let Some(mem) = &mut self.memory {
            mem.costs.fill(0);
            mem.live = 0;
            if let Some(vc) = &mut mem.views {
                vc.clear();
            }
        }
        *clean_leaf = true;
        Some(total_frames as u8)
    }
}

