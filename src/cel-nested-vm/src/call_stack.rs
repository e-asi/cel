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
      if !(celc_mir::codecs::is_builtin(name)||celc_async_mir::owned::is_host_intrinsic(name)){
       if let Some(&id)=ids_u16.get(name.as_str()).filter(|_|crate::nif::parse_nif_callee(name).is_none()){
        sites.resize(pc+1,NO_CALL);sites[pc]=id;
       }
      }
     }
    }
    sites.into_boxed_slice()
   }).collect();
   CallTarget{function:Arc::clone(body),vectors,sites,compiled:OnceLock::new()}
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
 /// Compile exactly the synchronous graph reachable from this segment. Segment
 /// entry names and helpers belong to the same immutable source plan.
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
 pub(crate) fn clear(&mut self){self.parents.clear();self.spare.clear();self.spare_bytes=0;self.bytes=0;self.storage_bytes=0;self.dynamic_depth=0;}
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
 /// Only continuation bookkeeping is allowed here. Computational operations
 /// must have a compiled checkpoint; there is no interpreter fallback.
 pub(crate) fn native_control_step(&mut self,owned_host:bool)->Result<Option<Completed>,Fault>{
  if !self.cursor.entered{self.enter()?;return Ok(None);}
  let function=Arc::clone(&self.function);let block=&function.blocks[self.cursor.block];
  match block.operations.get(self.cursor.next_op){
   Some(Op::Call{dest,name,args}) if celc_llvm::nested_llvm::checkpoints::host_call(&block.operations[self.cursor.next_op])=>{self.begin_call(name,args,Some(*dest))?;Ok(None)},
   Some(Op::CallUnit{name,args}) if celc_llvm::nested_llvm::checkpoints::host_call(&block.operations[self.cursor.next_op])=>{self.begin_call(name,args,None)?;Ok(None)},
   Some(_) if owned_host=>self.step_pinned(&function),
   Some(_)=>Err(invalid("native computation checkpoint missing; fallback disabled")),
   None=>self.exit(block.exit.as_ref().ok_or_else(||invalid("native block has no terminator"))?),
  }
 }
 pub(crate) fn native_install(&mut self,registers:&[Reg],values:Vec<Value>,count:usize)->Result<(),Fault>{
  if registers.len()!=values.len(){return Err(invalid("native checkpoint result count differs"));}
  for(reg,value)in registers.iter().zip(values){self.write(*reg,value)?;}
  self.cursor.next_op=self.cursor.next_op.checked_add(count).ok_or_else(||invalid("native cursor overflow"))?;Ok(())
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
     if output&&celc_async_mir::owned::is_host_intrinsic(name)||celc_mir::codecs::is_builtin(name)||celc_mir::const_table::is_const_table(name){continue;}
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
      if !(celc_mir::codecs::is_builtin(name) || output && celc_async_mir::owned::is_host_intrinsic(name)) {
       if let Some(&id)=ids.get(name.as_str()).filter(|_|crate::nif::parse_nif_callee(name).is_none()){
        sites.resize(pc+1,NO_CALL);sites[pc]=id;
       }
      }
     }
    }
    sites.into_boxed_slice()
   }).collect();
   CallTarget{function:body.clone(),vectors,sites,compiled:OnceLock::new()}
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
  if prepared.needs_calls{machine.calls=Some(State{functions:Arc::clone(&prepared.functions),targets:prepared.targets.clone(),current:prepared.entry,parents:Vec::new(),spare:Vec::new(),spare_bytes:0,bytes:0,storage_bytes:0,dynamic_depth:0});}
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
   Some(State{functions:Arc::clone(&prepared.functions),targets:prepared.targets.clone(),current:prepared.entry,parents:Vec::new(),spare:Vec::new(),spare_bytes:0,bytes:0,storage_bytes:0,dynamic_depth:0})
  }else{None};
  self.cursor=crate::Cursor{block:0,next_op:0,entered:false,predecessor:None};
  self.terminal=false;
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
 pub(crate) fn step_pinned(&mut self,function:&Arc<Function>)->Result<Option<Completed>,Fault>{
  if !Arc::ptr_eq(function,&self.function){return Err(invalid("instruction pin differs from active function"));}
  if !self.cursor.entered{self.enter()?;return Ok(None);}
  // Pin immutable code while registers/call frames change. Borrowing the Op
  // avoids cloning its variadic operands, names and aggregate constants at
  // every interpreter step (the operation still owns any result copies).
  let block=function.blocks.get(self.cursor.block).ok_or_else(||invalid("unknown call block"))?;
  if let Some(operation)=block.operations.get(self.cursor.next_op){
   match operation{
    Op::Call{dest,name,args}=>self.begin_call(name,args,Some(*dest))?,
    Op::CallUnit{name,args}=>self.begin_call(name,args,None)?,
    Op::Record{dest,fields} if !self.function.recoverable&&self.cursor.next_op+1==block.operations.len()
     &&matches!(block.exit,Some(nested::Exit::Return(ret)) if ret==*dest)=>{self.record_return(*dest,fields)?;self.cursor.next_op+=1;},
    other=>{let moved=self.vectors.as_ref().is_some_and(|v|v.moves_update_source(self.cursor.block,self.cursor.next_op));self.operation_moving(other,moved)?;self.cursor.next_op+=1;},
   }
   Ok(None)
  }else{
   let exit=block.exit.as_ref().ok_or_else(||invalid("unterminated call block"))?;
   self.exit(exit)
  }
 }
}

#[cfg(test)]
mod admission_tests {
 use super::*;
 #[test]
 fn preparation_accepts_large_register_layouts_without_artificial_cap(){
  let ast=celc_parser::parse("fn entry(value:i64)->i64{return value;}").unwrap();
  let mut functions=nested::lower_with_captures(&ast,&HashMap::new()).unwrap();
  let mut body=functions.remove(0);let first=body.kinds.len();body.kinds.resize(2049,celc_mir::sum_layout::ValueShape::I64);
  for index in first..body.kinds.len(){body.blocks[0].operations.push(Op::Const{dest:Reg(index),value:Value::I64(0)});}
  let function=Arc::new(body);let signatures=HashMap::from([(function.name.clone(),function.signature.clone())]);
  nested::verify(&function,&signatures).unwrap();
  let functions=Arc::new(HashMap::from([(function.name.clone(),Arc::clone(&function))]));
  assert!(Machine::prepare_functions(function,functions,false).is_ok());
 }
}
