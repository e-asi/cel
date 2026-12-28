//! Bounded ordinary-function execution of verified Typed MIR, without clang.
//!
//! The default backend compiles reachable ordinary functions with Cranelift.
//! Explicit interpreter modes share value operations with the Actor machine.
//!
//! Fuel is cumulative across calls and charged for input size before bulk
//! operations. Cancellation and deadlines are checked at scalar bundle
//! boundaries and before individual operations on the generic path. They
//! cannot preempt a Rust collection primitive already in progress. Memory
//! accounting conservatively includes live register/value storage, logical Vec
//! capacity, captured output and operation scratch. It excludes immutable MIR,
//! allocator metadata and host RSS, and is not a hard process memory limit.
use std::collections::HashMap;
use std::fmt;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering};
use std::sync::Arc;
use std::time::Instant;
use cel_code_lifetime::CodeImage;
use celc_mir::heap_codec;
use celc_mir::nested::{self,Exit,Function,Op,Reg,Signature};
use celc_mir::sum_layout::{Value,ValueShape};
use celc_parser::value_builtins::{self,ValueBuiltin};
use super::{Cursor,Fault,Machine};
use super::eval_bundles::Bundles;
use super::eval_flow::{Flow,ScalarPhi};
use super::eval_registers::ScalarRegisters;
use super::eval_scalars::{RegisterSlot,ScalarKind};
use celc_mir::vector_liveness::{updated_source,Phi,PhiEdge,Transfer,VectorPlan};
pub(super) use nested::operand_iter;

#[path="eval_bytecode.rs"]
mod bytecode;
#[path="eval_compiled.rs"]
mod compiled;

/// Execution paths exposed for differential tests and performance comparisons.
/// Normal VM execution compiles before entry. The interpreter and promotion
/// policy are available explicitly for differential tests and benchmarks.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub enum Engine{
 Mir,
 Bytecode,
 BytecodeStack,
 #[default]
 CraneliftJit,
 /// Starts on Tier 0 (`BytecodeStack`/`Mir`) with zero JIT compile cost and
 /// promotes hot functions to Tier 1 (`CraneliftJit`) once call/fuel thresholds fire.
 Tiered,
}

/// Default call-count threshold before `Engine::Tiered` compiles and promotes to Tier 1.
pub const DEFAULT_JIT_PROMOTION_THRESHOLD:u64=64;
const JIT_FUEL_PROMOTION_MULTIPLIER:u64=1024;

pub(crate) fn initial_jit_promotion_threshold()->u64{
 std::env::var("CEL_JIT_THRESHOLD")
  .ok()
  .and_then(|raw|raw.trim().parse::<u64>().ok())
  .unwrap_or(DEFAULT_JIT_PROMOTION_THRESHOLD)
}

#[derive(Clone,Debug)]
pub struct Options{
 pub max_depth:usize,
 pub max_memory_bytes:usize,
 pub max_output_bytes:usize,
 pub deadline:Option<Instant>,
 pub cancel:Option<Arc<AtomicBool>>,
}
impl Default for Options{
 fn default()->Self{Self{
  max_depth:4096,max_memory_bytes:usize::MAX,
  max_output_bytes:usize::MAX,deadline:None,cancel:None,
 }}
}
impl Options{
 fn check_control(&self)->Result<(),Error>{
  if self.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire)){return Err(Error::Cancelled);}
  if self.deadline.is_some_and(|deadline|Instant::now()>=deadline){return Err(Error::DeadlineExceeded);}
  Ok(())
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Error{
 InvalidPlan(String),InvalidValue(String),DepthExceeded,
 MemoryExceeded,OutputExceeded,Cancelled,DeadlineExceeded,ShutdownTimeout,Runtime(Fault),
}
impl Error{
 pub fn code(&self)->&'static str{match self{
  Self::InvalidPlan(_)=>"E_INVALID_PLAN",Self::InvalidValue(_)=>"E_INVALID_VALUE",
  Self::DepthExceeded=>"E_DEPTH",
  Self::MemoryExceeded=>"E_MEMORY",Self::OutputExceeded=>"E_OUTPUT",
  Self::Cancelled=>"E_CANCELLED",Self::DeadlineExceeded=>"E_DEADLINE",
  Self::ShutdownTimeout=>"E_SHUTDOWN_TIMEOUT",
  Self::Runtime(_)=>"E_RUNTIME",
 }}
 pub fn normalize_uncaught_top_level(self)->Self{
  match self{
   Self::Runtime(f)=>Self::Runtime(f.normalize_uncaught_top_level()),
   other=>other,
  }
 }
}
impl fmt::Display for Error{
 fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{
  match self{
   Self::InvalidPlan(message)|Self::InvalidValue(message)=>write!(f,"{}: {message}",self.code()),
   Self::Runtime(fault)=>write!(f,"{}: {fault:?}",self.code()),
   _=>f.write_str(self.code()),
  }
 }
}
impl std::error::Error for Error{}
impl From<Fault> for Error{
 fn from(error:Fault)->Self{match error{
  Fault::Cancelled=>Self::Cancelled,Fault::DeadlineExceeded=>Self::DeadlineExceeded,
  Fault::DepthExceeded=>Self::DepthExceeded,Fault::MemoryExceeded=>Self::MemoryExceeded,
  Fault::OutputExceeded=>Self::OutputExceeded,
  Fault::InvalidPlan(message)=>Self::InvalidPlan(message),
  Fault::InvalidValue(message)=>Self::InvalidValue(message),
  other=>Self::Runtime(other),
 }}
}
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct Stats{
 pub fuel_used:u64,pub steps:u64,pub max_depth:usize,
 /// Conservative accounted live bytes plus operation scratch, not host RSS.
 pub peak_memory_bytes:usize,
 /// A whole-function JIT kernel has no per-operation accounting. When this is
 /// true the counters above are zero by definition, NOT measurements: a caller
 /// must not read them as "this program consumed no fuel/memory". Interpreter
 /// and session paths leave it false and report real usage.
 pub jit_unaccounted:bool,
 /// Actual execution backend identifier (`bytecode-stack`, `bytecode`, `mir`, `jit`, etc.).
 pub backend:&'static str,
 /// Frame convention used by executing Cranelift code. Empty for other engines.
 pub jit_frames:&'static str,
}
impl Stats{
 #[inline]
 pub(crate) fn merge(&mut self,other:&Self){
  fn label(old:&'static str,new:&'static str)->&'static str{
   if std::ptr::eq(old,new)||new.is_empty()||old==new{old}else if old.is_empty(){new}else{"mixed"}
  }
  self.backend=label(self.backend,other.backend);
  self.jit_frames=label(self.jit_frames,other.jit_frames);
  self.merge_usage(other);
 }
 #[inline]
 pub(crate) fn merge_usage(&mut self,other:&Self){
  self.jit_unaccounted|=other.jit_unaccounted;
  self.fuel_used=self.fuel_used.saturating_add(other.fuel_used);
  self.steps=self.steps.saturating_add(other.steps);
  self.max_depth=self.max_depth.max(other.max_depth);
  self.peak_memory_bytes=self.peak_memory_bytes.max(other.peak_memory_bytes);
 }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Outcome{
 pub reply:Option<Value>,pub output:Vec<u8>,pub stats:Stats,pub error:Option<Error>,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct JitExplanation{
 pub name:String,
 pub tier:&'static str,
 pub reason:Option<String>,
}
/// A successful session return carries bindings separately from its ordinary
/// reply. Errors always discard every candidate binding, while preserving the
/// invocation's captured output and statistics.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct SessionOutcome{pub outcome:Outcome,pub bindings:Vec<Value>}

/// A compiled Shell submission with independent retained values at its root return.
pub struct SessionProgram{
 program:Program,entry:String,bindings:Vec<ValueShape>,returns:HashMap<usize,Vec<Reg>>,
}
impl SessionProgram{
 pub fn new(plan:nested::session::Plan)->Result<Self,Error>{
  nested::session::verify(&plan).map_err(|error|Error::InvalidPlan(error.0))?;
  let returns=plan.returns.into_iter().map(|site|(site.block.0,site.values)).collect();
  let program=Program::prepare(plan.functions,Some((&plan.entry,&returns)))?;
  program.prepare_resumable_one_shot(&plan.entry)?;
  Ok(Self{program,entry:plan.entry,bindings:plan.bindings,returns})
 }
 pub fn run(&self,parameters:&[Value],options:Options)->SessionOutcome{
  self.run_with_output(parameters,options,Vec::new())
 }
 /// Continue an invocation's captured output without copying previous chunks.
 /// The supplied buffer counts against this segment's total memory/output
 /// limits; only new execution is charged to the returned fuel statistics.
 pub(super) fn run_with_output(&self,parameters:&[Value],mut options:Options,output:Vec<u8>)->SessionOutcome{
  // Runner counts the logical output length. Preserve and separately reserve
  // capacity already allocated by previous async segments, without charging
  // their old bytes to this segment's fuel a second time.
  let memory_limit=options.max_memory_bytes;
  let output_spare=output.capacity().saturating_sub(output.len());
  options.max_memory_bytes=options.max_memory_bytes.saturating_sub(output_spare);
  let mut runner=Runner{program:&self.program,session:Some(self),allow_native_callees:true,caller_prefix:Vec::new(),options,frames:Vec::new(),
   prepaid:false,checks:CONTROL_INTERVAL,live_bytes:0,retained:Vec::new(),retained_bytes:0,output,stats:Stats{backend:"cranelift-jit",jit_frames:"resumable",..Stats::default()},spare:FrameBuffers::default(),exc_class:None,exc_reason:None,exc_trace:String::new()};
  let result=if runner.output.len()>runner.options.max_output_bytes{Err(Error::OutputExceeded)}
   else if runner.output.capacity()>memory_limit{Err(Error::MemoryExceeded)}
   else{
    runner.memory(0).and_then(|()|runner.execute_compiled(&self.entry,parameters))
   };
  runner.stats.peak_memory_bytes=runner.stats.peak_memory_bytes.saturating_add(output_spare).max(runner.output.capacity());
  let (reply,error,bindings)=match result{
   Ok(reply)=>(reply,None,std::mem::take(&mut runner.retained)),
   Err(error)=>{runner.retained.clear();(None,Some(error.normalize_uncaught_top_level()),Vec::new())},
  };
  SessionOutcome{outcome:Outcome{reply,output:runner.output,stats:runner.stats,error},bindings}
 }
}
/// A closed set of concrete, synchronous ordinary functions. Construction
/// verifies each function against the linked definitions and runtime intrinsics,
/// and resolves calls to ordinary functions, builtins, and declared NIFs.
impl crate::cranelift_jit::ResumableCalleeHost for Program {
 fn call_resumable(
  &self,
  callee: &str,
  args: &[Value],
  options: Options,
  caller_frames: Vec<crate::owned_async::FrameLocation>,
 ) -> Outcome {
  self.run_resumable_with_prefix(callee, args, options, caller_frames)
 }
}

pub struct Program{
 functions:Vec<PreparedFunction>,
 function_ids:HashMap<String,usize>,
 value_signatures:Vec<Signature>,
 heap_operations:Vec<heap_codec::Prepared>,
 const_tables:Vec<Arc<celc_mir::const_table::ConstTable>>,
 nif_targets:Vec<(String,String)>,
 pin:Arc<CodeImage>,
 bytecode:std::sync::OnceLock<Vec<Option<bytecode::Code>>>,
 cranelift:crate::cranelift_jit::EntryCache,
 jit_promotion_threshold:AtomicU64,
 call_counts:Vec<AtomicU64>,
 fuel_counts:Vec<AtomicU64>,
}
struct PreparedFunction{
 compiled:std::sync::OnceLock<Result<crate::resumable_jit::Body,String>>,
 compiled_graph:std::sync::OnceLock<Result<(),Error>>,
 function:Arc<Function>,
 calls:Box<[Box<[Option<CallTarget>]>]>,
 vectors:Option<Arc<VectorPlan>>,
 bundles:Option<Bundles>,
 flow:Flow,
 registers:ScalarRegisters,
}
#[derive(Clone,Copy)]
enum ExcIntrinsic{
 Class,
 Reason,
 Trace,
 SavedTrace,
 Raise,
 Rethrow,
 RethrowSaved,
}
impl ExcIntrinsic{
 fn from_name(name:&str)->Option<Self>{
  Some(match name{
   nested::EXC_CLASS_INTRINSIC=>Self::Class,
   nested::EXC_REASON_INTRINSIC=>Self::Reason,
   nested::EXC_TRACE_INTRINSIC=>Self::Trace,
   nested::EXC_SAVED_TRACE_INTRINSIC=>Self::SavedTrace,
   nested::EXC_RAISE_INTRINSIC=>Self::Raise,
   nested::EXC_RETHROW_INTRINSIC=>Self::Rethrow,
   nested::EXC_RETHROW_SAVED_INTRINSIC=>Self::RethrowSaved,
   _=>return None,
  })
 }
}
#[derive(Clone,Copy)]
enum CallTarget{
 Function(usize),
 Value(ValueBuiltin),
 Heap(usize),
 ConstTable(usize),
 Print(Print),
 Stacktrace,
 Exc(ExcIntrinsic),
 Nif(usize),
}
#[derive(Clone,Copy)]
enum Print{Text,I64,U64,Bool}
impl Print{
 fn from_name(name:&str)->Option<Self>{
  Some(match name{
   "print"=>Self::Text,
   "print_i64"=>Self::I64,
   "print_u64"=>Self::U64,
   "print_bool"=>Self::Bool,
   _=>return None,
  })
 }
}
impl Program{
 pub fn new(functions:Vec<Function>)->Result<Self,Error>{
  Self::prepare(functions,None)
 }
 fn prepare(functions:Vec<Function>,retained:Option<(&str,&HashMap<usize,Vec<Reg>>)>) -> Result<Self,Error>{
  if functions.is_empty(){
   return Err(Error::InvalidPlan("ordinary program needs at least 1 function".into()));
  }
  let mut signatures=nested::intrinsic_signatures();
  let mut function_ids=HashMap::with_capacity(functions.len());
  for (index,function) in functions.iter().enumerate(){
   if function.recoverable||!function.captures.is_empty()||function.blocks.iter()
    .any(|block|matches!(block.exit,Some(Exit::ReturnCaptured{..}))){
    return Err(Error::InvalidPlan("ordinary execution does not accept Actor captures/recoverable functions".into()));
   }
   if signatures.insert(function.name.clone(),function.signature.clone()).is_some(){
    return Err(Error::InvalidPlan(format!("duplicate or reserved function {}",function.name)));
   }
   function_ids.insert(function.name.clone(),index);
  }
  let mut heap_operations=Vec::new();
  let mut heap_ids=HashMap::new();
  let mut const_tables=Vec::new();
  let mut const_table_ids=HashMap::new();
  let mut nif_targets=Vec::new();
  let mut nif_ids=HashMap::new();
  let functions=functions.into_iter().map(|function|{
   nested::verify(&function,&signatures).map_err(|error|Error::InvalidPlan(error.0))?;
   let calls=function.blocks.iter().map(|block|{
    let mut calls=Vec::new();
    for (index,op) in block.operations.iter().enumerate(){
     let (Op::Call{name,..}|Op::CallUnit{name,..})=op else{continue;};
     // Codec declarations supplied by the compiler still dispatch to the
     // intrinsic. The verifier applies the same priority to their signatures.
     let target=if let Some(builtin)=ValueBuiltin::from_name(name){CallTarget::Value(builtin)}
     else if let Some(print)=Print::from_name(name){CallTarget::Print(print)}
     else if name==nested::STACKTRACE{CallTarget::Stacktrace}
     else if let Some(exc)=ExcIntrinsic::from_name(name){CallTarget::Exc(exc)}
     else if let Some((module,func))=crate::nif::parse_nif_callee(name){
      let id=if let Some(&id)=nif_ids.get(name){id}else{
       let id=nif_targets.len();
       nif_targets.push((module.to_owned(),func.to_owned()));
       nif_ids.insert(name.clone(),id);
       id
      };
      CallTarget::Nif(id)
     }
     else if let Some(table)=function.const_table(name).cloned(){
      let id=if let Some(&id)=const_table_ids.get(name){id}else{
       let id=const_tables.len();
       const_tables.push(table);
       const_table_ids.insert(name.clone(),id);
       id
      };
      CallTarget::ConstTable(id)
     }
     else if heap_codec::is_builtin(name){
      let id=if let Some(&id)=heap_ids.get(name){id}else{
       let id=heap_operations.len();
       heap_operations.push(heap_codec::Prepared::new(name).map_err(Error::InvalidPlan)?);
       heap_ids.insert(name.clone(),id);
       id
      };
      CallTarget::Heap(id)
     }else{
      CallTarget::Function(*function_ids.get(name)
       .ok_or_else(||Error::InvalidPlan(format!("unknown callee {name}")))?)
     };
     calls.resize(index+1,None);
     calls[index]=Some(target);
    }
    Ok(calls.into_boxed_slice())
   }).collect::<Result<Box<[_]>,Error>>()?;
   let returns=retained.filter(|(entry,_)|*entry==function.name).map(|(_,sites)|sites);
   let vectors=VectorPlan::build(&function,returns).map(Arc::new);
   // Only the diagnostic interpreters use bundles, physical scalar
   // slots and threaded edges. Shell submissions always compile their graph.
   let has_fault_targets=function.blocks.iter().any(|b|b.fault_target.is_some());
   let (registers,bundles,flow)=if retained.is_some()||has_fault_targets{
    (ScalarRegisters::default(),None,Flow::default())
   }else{
    let registers=ScalarRegisters::build(&function);
    let bundles=Bundles::build(&function,&registers);
    let flow=Flow::build(&function,bundles.is_some(),vectors.as_deref(),&registers);
    (registers,bundles,flow)
   };
   Ok(PreparedFunction{function:Arc::new(function),calls,vectors,bundles,flow,registers,compiled:Default::default(),compiled_graph:Default::default()})
  }).collect::<Result<Vec<_>,Error>>()?;
  let value_signatures=value_builtins::NAMES.iter()
   .map(|name|signatures.remove(*name).expect("registered value intrinsic")).collect();
  let bytecode=std::sync::OnceLock::new();
  if retained.is_some(){let _=bytecode.set(Vec::new());}
  let fn_count=functions.len();
  let call_counts=(0..fn_count).map(|_|AtomicU64::new(0)).collect();
  let fuel_counts=(0..fn_count).map(|_|AtomicU64::new(0)).collect();
  Ok(Self{functions,function_ids,value_signatures,heap_operations,const_tables,nif_targets,
   pin:Arc::new(CodeImage::new(0,[0;32],0,())),bytecode,cranelift:crate::cranelift_jit::EntryCache::new_with_bridge(fn_count,true),
   jit_promotion_threshold:AtomicU64::new(initial_jit_promotion_threshold()),
   call_counts,fuel_counts})
 }
 pub fn set_jit_promotion_threshold(&self,threshold:u64){
  self.jit_promotion_threshold.store(threshold,Ordering::Relaxed);
 }
 pub fn is_jit_compiled(&self)->bool{
  self.cranelift.is_compiled()||self.functions.iter().any(|f|matches!(f.compiled_graph.get(),Some(Ok(()))))
 }
 pub fn run_tiered(&self,entry:&str,parameters:&[Value],options:Options)->Outcome{
  self.run_with_engine(entry,parameters,options,Engine::Tiered)
 }
 fn cranelift_program(&self,entry:&str)->Result<&crate::cranelift_jit::CompiledProgram,crate::cranelift_jit::CompileFailure>{
  self.cranelift.require(entry,|name|{
   let id=*self.function_ids.get(name)?;
   Some((id,self.functions[id].function.as_ref()))
  })
 }
 /// Compile the reachable call graph and verify that its host entry can be invoked.
 /// The prepared machine code is shared by later calls on this program.
 pub fn prepare_jit(&self,entry:&str)->Result<(),Error>{
  self.jit_entry(entry).map(|_|())
 }
 /// Eagerly validate both the native JIT image and the cooperative/resumable
 /// fallback image (used by `cel check` and state migration preflight).
 pub fn prepare_all(&self,entry:&str)->Result<(),Error>{
  self.jit_entry(entry)?;
  self.prepare_resumable(entry)
 }
 fn jit_entry(&self,entry:&str)->Result<Option<&crate::cranelift_jit::CompiledProgram>,Error>{
  use crate::cranelift_jit::CompileFailure;
  match self.cranelift_program(entry){
   Ok(image)=>Ok(Some(image)),
   Err(CompileFailure::NeedsResumable)=>self.prepare_resumable(entry).map(|()|None),
   Err(CompileFailure::Invalid(message))=>Err(Error::InvalidPlan(format!("cannot compile {entry}: {message}"))),
  }
 }
 fn function(&self,name:&str)->Option<&PreparedFunction>{
  self.function_ids.get(name).map(|&index|&self.functions[index])
 }
 pub fn run(&self,entry:&str,parameters:&[Value],options:Options)->Outcome{
  self.run_with_engine(entry,parameters,options,Engine::default())
 }
 pub fn supports_bytecode(&self,entry:&str)->bool{
  self.function_ids.get(entry).and_then(|&id|self.bytecode().get(id))
   .is_some_and(Option::is_some)
 }
 fn bytecode(&self)->&[Option<bytecode::Code>]{
  self.bytecode.get_or_init(||bytecode::prepare(&self.functions))
 }
 pub fn explain_jit(&self)->Vec<JitExplanation>{
  use crate::cranelift_jit::CompileFailure;
  self.functions.iter().map(|prepared|{
   let func=prepared.function.as_ref();
   let name=func.name.clone();
   match self.cranelift_program(&name){
    Ok(_)=>JitExplanation{name,tier:"native",reason:None},
    Err(CompileFailure::NeedsResumable)=>{
     let local=crate::cranelift_jit::explain_ineligible(func);
     let reason=if local=="unknown reason"{
      "callee requires resumable or MIR".to_string()
     }else{
      local
     };
     match self.prepare_resumable(&name){
      Ok(())=>JitExplanation{name,tier:"resumable",reason:Some(reason)},
      Err(err)=>JitExplanation{name,tier:"mir",reason:Some(format!("{reason}; resumable: {err}"))},
     }
    }
    Err(CompileFailure::Invalid(msg))=>JitExplanation{name,tier:"mir",reason:Some(msg)},
   }
  }).collect()
 }
 pub fn supports_cranelift_jit(&self,entry:&str)->bool{
  self.prepare_jit(entry).is_ok()
 }
 pub fn run_with_engine(&self,entry:&str,parameters:&[Value],options:Options,engine:Engine)->Outcome{
  if engine==Engine::CraneliftJit{
   let mut out=self.jit_entry(entry).and_then(|compiled|match compiled{
    Some(image)=>image.run_with_resumable_host(entry,parameters,&options,Some(self),||self.run_resumable_with_native(entry,parameters,options.clone())).ok_or_else(||Error::InvalidPlan(format!("missing prepared JIT entry {entry}"))),
    None=>Ok(self.run_resumable_with_native(entry,parameters,options)),
   }).unwrap_or_else(|error|Outcome{reply:None,output:Vec::new(),stats:Stats::default(),error:Some(error)});
   out.error=out.error.map(Error::normalize_uncaught_top_level);
   return out;
  }
  if engine==Engine::Tiered{
   let threshold=self.jit_promotion_threshold.load(Ordering::Relaxed);
   if threshold>0{
    if let Some(&id)=self.function_ids.get(entry){
     let calls=self.call_counts[id].fetch_add(1,Ordering::Relaxed)+1;
     let fuel_acc=self.fuel_counts[id].load(Ordering::Relaxed);
     let fuel_threshold=threshold.saturating_mul(JIT_FUEL_PROMOTION_MULTIPLIER);
     if calls>=threshold||fuel_acc>=fuel_threshold{
      if let Some(mut out)=self.cranelift_program(entry).ok().and_then(|prog|prog.run_with_resumable_host(entry,parameters,&options,Some(self),||self.run_resumable_with_native(entry,parameters,options.clone()))){
       out.error=out.error.map(Error::normalize_uncaught_top_level);
       return out;
      }
     }
    }
   }
  }
  if engine!=Engine::Mir{
   let bytecode=self.bytecode();
   if let Some(code)=self.function_ids.get(entry).and_then(|&id|bytecode.get(id)).and_then(Option::as_ref){
    let mut out=bytecode::run(bytecode,code,parameters,options,engine);
    out.stats.backend=if engine==Engine::Bytecode{"bytecode"}else{"bytecode-stack"};
    if engine==Engine::Tiered{
     if let Some(&id)=self.function_ids.get(entry){
      self.fuel_counts[id].fetch_add(out.stats.fuel_used,Ordering::Relaxed);
     }
    }
    return out;
   }
  }
  let mut runner=Runner{program:self,session:None,allow_native_callees:false,caller_prefix:Vec::new(),options,frames:Vec::new(),
   prepaid:false,checks:CONTROL_INTERVAL,live_bytes:0,retained:Vec::new(),retained_bytes:0,output:Vec::new(),stats:Stats{backend:"mir",..Stats::default()},spare:FrameBuffers::default(),exc_class:None,exc_reason:None,exc_trace:String::new()};
  let result=runner.execute(entry,parameters);
  let (reply,error)=match result{Ok(reply)=>(reply,None),Err(error)=>(None,Some(error.normalize_uncaught_top_level()))};
  if engine==Engine::Tiered{
   if let Some(&id)=self.function_ids.get(entry){
    self.fuel_counts[id].fetch_add(runner.stats.fuel_used,Ordering::Relaxed);
   }
  }
  Outcome{reply,output:runner.output,stats:runner.stats,error}
 }
}

#[derive(Clone,Copy,Debug,Default)]
struct Metric{bytes:usize,work:u64}
pub(super) fn binary_reader_width(op:celc_parser::value_builtins::ValueBuiltin)->Option<usize>{
 use celc_parser::value_builtins::ValueBuiltin::*;
 match op{BinaryUnpackU64|BinaryReadI64|BinaryReadF64=>Some(8),BinaryReadUtf8Char|BinaryReadUtf16Char|BinaryReadUtf32Char=>Some(4),_=>None}
}
// Bounds shared by interpreted value calls and the JIT codec helper.
pub(super) fn value_call_budget(input_bytes:usize,input_work:u64)->Result<(u64,usize),Error>{
 let work=input_work.saturating_mul(4).saturating_add(1);
 let bytes=add(mul(input_bytes,44)?,1024)?;
 Ok((work,bytes))
}
pub(super) const VECTOR_PHI_SLOT_BYTES:usize=size_of::<Option<(Reg,Value,Metric)>>();
/// Cold companion to `Frame::slot`. The message is only built on the failure
/// path, which keeps the hot slot lookup small enough to inline.
#[cold]
#[inline(never)]
fn unavailable_register(reg:Reg)->Error{
 Error::InvalidPlan(format!("SSA register {} unavailable",reg.0))
}
fn add(a:usize,b:usize)->Result<usize,Error>{a.checked_add(b).ok_or(Error::MemoryExceeded)}
fn mul(a:usize,b:usize)->Result<usize,Error>{a.checked_mul(b).ok_or(Error::MemoryExceeded)}
fn work_add(a:u64,b:u64)->Result<u64,Error>{Ok(a.saturating_add(b))}
fn children_metric(result:&mut Metric,values:&[Value],capacity:usize)->Result<(),Error>{
 result.bytes=add(result.bytes,mul(capacity,size_of::<Value>())?)?;
 for value in values{
  let child=metric(value)?;
  result.bytes=add(result.bytes,child.bytes-size_of::<Value>())?;
  result.work=work_add(result.work,child.work)?;
 }
 Ok(())
}
fn metric(value:&Value)->Result<Metric,Error>{
 let mut result=Metric{bytes:size_of::<Value>(),work:1};
 match value{
  Value::Text(text)=>{result.bytes=add(result.bytes,text.capacity())?;result.work=work_add(result.work,text.len() as u64)?;}
  Value::Atom(name)=>{result.bytes=add(result.bytes,name.len())?;result.work=work_add(result.work,name.len() as u64)?;}
  Value::Bytes(bytes)=>{result.bytes=add(result.bytes,bytes.capacity())?;result.work=work_add(result.work,bytes.len() as u64)?;}
  Value::Array(values)|Value::Slice(values)|Value::Record(values)=>children_metric(&mut result,values,values.capacity())?,
  Value::Vector{elements,capacity}=>children_metric(&mut result,elements,(*capacity).max(elements.capacity()))?,
  Value::Map(entries)=>{
   result.bytes=add(result.bytes,entries.storage_bytes())?;
   for (key,value) in entries{
    for child in [key,value]{
     let child=metric(child)?;result.bytes=add(result.bytes,child.bytes-size_of::<Value>())?;
     result.work=work_add(result.work,child.work)?;
    }
   }
  }
  Value::Some(child)|Value::Ok(child)|Value::Err(child)|Value::Variant{payload:Some(child),..}=>{
   let child=metric(child)?;result.bytes=add(result.bytes,child.bytes)?;
   result.work=work_add(result.work,child.work)?;
  }
  Value::I64(_)|Value::U64(_)|Value::Owned(_)|Value::Wide(_)|Value::Char(_)|Value::Float(_)|Value::Bool(_)|Value::None|Value::Variant{payload:None,..}=>{},
 }
 Ok(result)
}
pub(super) fn logical_value_bytes(value:&Value)->Result<usize,Fault>{
 metric(value).map(|metric|metric.bytes).map_err(|error|Fault::InvalidValue(error.to_string()))
}
/// Shapes whose values never own child storage, so every element of a
/// container of this shape contributes exactly one `Value` slot and one unit of work.
pub(super) fn fixed_scalar(shape:&ValueShape)->bool{
 matches!(shape,ValueShape::I64|ValueShape::U64|ValueShape::Narrow(_)|ValueShape::Wide(_)
  |ValueShape::Float(_)|ValueShape::Bool|ValueShape::Char)
}
/// Same result as `metric` for a value of `shape`, in O(1) for sequences and
/// maps of fixed scalars instead of walking every element.
fn typed_metric(value:&Value,shape:&ValueShape)->Result<Metric,Error>{
 let slot=size_of::<Value>();
 let sequence=|len:usize,slots:usize|->Result<Metric,Error>{
  Ok(Metric{bytes:add(slot,mul(slots,slot)?)?,work:work_add(1,len as u64)?})
 };
 match (shape,value){
  // A struct whose fields are all fixed scalars owns exactly one slot per
  // field, so its cost is a constant instead of a walk over the fields.
  // For structs with container fields (e.g. Queue, Set), recurse via
  // typed_metric so Vec/Map of fixed scalars stay O(1).
  (ValueShape::Struct{fields,..},Value::Record(values))
   if fields.len()==values.len()=>{
    if fields.iter().all(|(_,field)|fixed_scalar(field)){
     return sequence(values.len(),values.capacity());
    }
    let mut result=Metric{bytes:add(slot,mul(values.capacity(),slot)?)?,work:1};
    for (val,(_,field_shape)) in values.iter().zip(fields){
     let child=typed_metric(val,field_shape)?;
     result.bytes=add(result.bytes,child.bytes-slot)?;
     result.work=work_add(result.work,child.work)?;
    }
    Ok(result)
  }
  (ValueShape::Option(inner),Value::Some(child))=>{
   let m=typed_metric(child,inner)?;
   Ok(Metric{bytes:add(slot,m.bytes)?,work:work_add(1,m.work)?})
  }
  (ValueShape::Option(_),Value::None)=>Ok(Metric{bytes:slot,work:1}),
  (ValueShape::Result(ok,_),Value::Ok(child))=>{
   let m=typed_metric(child,ok)?;
   Ok(Metric{bytes:add(slot,m.bytes)?,work:work_add(1,m.work)?})
  }
  (ValueShape::Result(_,err),Value::Err(child))=>{
   let m=typed_metric(child,err)?;
   Ok(Metric{bytes:add(slot,m.bytes)?,work:work_add(1,m.work)?})
  }
  (ValueShape::Vector(element),Value::Vector{elements,capacity}) if fixed_scalar(element)=>
   sequence(elements.len(),(*capacity).max(elements.capacity())),
  (ValueShape::Array(element,_)|ValueShape::Slice(element),Value::Array(values)|Value::Slice(values))
   if fixed_scalar(element)=>sequence(values.len(),values.capacity()),
  (ValueShape::Map(_),Value::Map(entries))
   if shape.map_parts().is_ok_and(|(key,value)|fixed_scalar(key)&&fixed_scalar(value))=>Ok(Metric{
    bytes:add(slot,entries.storage_bytes())?,
    work:1u64.saturating_add((entries.len() as u64).saturating_mul(2)),
   }),
  (ValueShape::Map(_),Value::Map(entries))
   if shape.map_parts().is_ok_and(|(key,value)|matches!(key,ValueShape::HeapText|ValueShape::Text)&&fixed_scalar(value))=>{
    let mut bytes=add(slot,entries.storage_bytes())?;
    let mut work=1u64.saturating_add((entries.len() as u64).saturating_mul(2));
    for (k,_) in entries{
     if let Value::Text(text)=k{
      bytes=add(bytes,text.capacity())?;
      work=work_add(work,text.len() as u64)?;
     }
    }
    Ok(Metric{bytes,work})
   },
  _=>metric(value),
 }
}
pub(super) fn typed_logical_bytes(value:&Value,shape:&ValueShape)->Result<usize,Fault>{
 typed_metric(value,shape).map(|metric|metric.bytes).map_err(|error|Fault::InvalidValue(error.to_string()))
}
pub(super) fn typed_value_work(value:&Value,shape:&ValueShape)->Result<u64,Fault>{
 typed_metric(value,shape).map(|metric|metric.work).map_err(|_|Fault::MemoryExceeded)
}
pub(super) fn entry_copy_cost(value:&Value,shape:&ValueShape)->Result<(usize,u64),Error>{
 let input=typed_metric(value,shape)?;
 Ok((input.bytes,input.work.saturating_mul(4)))
}
struct Frame<'a>{machine:Machine,prepared:&'a PreparedFunction,slots:Vec<RegisterSlot>,bytes:usize,return_to:Option<Reg>,inline_scalars:bool,scalar_validated:Option<crate::resumable_jit::ScalarValidated>}
#[derive(Default)]
struct FrameBuffers{
 registers:Vec<Option<Value>>,
 slots:Vec<RegisterSlot>,
}
const MAX_SPARE_FRAME_BYTES:usize=64*1024;

impl<'a> Frame<'a>{
 fn storage(function:&Function)->Result<usize,Error>{
  add(size_of::<Self>(),mul(function.kinds.len(),size_of::<Option<Value>>()+size_of::<RegisterSlot>())?)
 }
 fn new(
  prepared:&'a PreparedFunction,values:impl ExactSizeIterator<Item=Result<Value,Error>>,
  return_to:Option<Reg>,pin:Arc<CodeImage>,buffers:FrameBuffers,inline_scalars:bool,
 )->Result<Self,Error>{
  let function=&prepared.function;
  if function.parameters.len()!=values.len(){return Err(Error::InvalidValue("parameter count mismatch".into()));}
  let mut frame=Self::with_buffers(prepared,return_to,pin,buffers,inline_scalars)?;
  for ((reg,value),shape) in function.parameters.iter().zip(values).zip(&function.signature.parameters){
   frame.store_parameter(*reg,shape,value?)?;
  }
  Ok(frame)
 }
 fn with_buffers(
  prepared:&'a PreparedFunction,return_to:Option<Reg>,pin:Arc<CodeImage>,mut buffers:FrameBuffers,inline_scalars:bool,
 )->Result<Self,Error>{
  let function=&prepared.function;
  let bytes=Self::storage(function)?;
  buffers.registers.resize_with(function.kinds.len(),||None);
  buffers.slots.resize(function.kinds.len(),RegisterSlot::default());
  Ok(Self{machine:Machine{code:pin,function:Arc::clone(function),registers:buffers.registers,
   cursor:Cursor{block:0,next_op:0,entered:false,predecessor:None},terminal:false,memory:None,calls:None,jit:None,active_body:None,
   vectors:if inline_scalars{None}else{prepared.vectors.clone()},exc:None},
   prepared,slots:buffers.slots,bytes,return_to,inline_scalars,scalar_validated:None})
 }
 fn store_parameter(&mut self,reg:Reg,shape:&ValueShape,value:Value)->Result<(),Error>{
  shape.validate_value(&value).map_err(|e|Error::InvalidValue(e.0))?;
  let cost=metric(&value)?;
  self.bytes=add(self.bytes,cost.bytes-size_of::<Value>())?;
  self.store(reg,value,cost)
 }
 /// Callee arguments were already checked against the signature when the
 /// program was verified and their shape is static, so a sequence or map of
 /// scalars costs O(1) here instead of a walk over every element.
 fn store_verified_parameter(&mut self,reg:Reg,shape:&ValueShape,value:Value)->Result<(),Error>{
  let cost=typed_metric(&value,shape)?;
  self.bytes=add(self.bytes,cost.bytes-size_of::<Value>())?;
  self.store(reg,value,cost)
 }
 fn recycle(&mut self)->FrameBuffers{
  let storage=self.machine.registers.capacity()*size_of::<Option<Value>>()
   + self.slots.capacity()*size_of::<RegisterSlot>();
  if storage>MAX_SPARE_FRAME_BYTES{return FrameBuffers::default();}
  // Drop every owned value before returning the empty buffers. Logical
  // accounting continues to use the active frame's original register count.
  self.machine.registers.clear();
  self.slots.clear();
  FrameBuffers{registers:std::mem::take(&mut self.machine.registers),slots:std::mem::take(&mut self.slots)}
 }
 fn scalar_kind(&self,reg:Reg)->Option<ScalarKind>{
  if !self.inline_scalars{return None;}
  self.prepared.bundles.as_ref()?;
  ScalarKind::of(&self.prepared.function.kinds[reg.0])
 }
 fn scalar_slot(kind:ScalarKind,value:&Value)->Result<RegisterSlot,Error>{
  kind.bits(value).map(RegisterSlot::scalar)
   .ok_or_else(||Error::InvalidPlan("verified scalar register type mismatch".into()))
 }
 fn store(&mut self,reg:Reg,value:Value,cost:Metric)->Result<(),Error>{
  if let Some(kind)=self.scalar_kind(reg){
   self.slots[self.prepared.registers.get(reg).0]=Self::scalar_slot(kind,&value)?;
   self.machine.registers[reg.0]=None;
  }else{
   self.slots[reg.0]=RegisterSlot{bytes:cost.bytes,word:cost.work};
   self.machine.registers[reg.0]=Some(value);
  }
  Ok(())
 }
 fn read_value(&self,reg:Reg)->Result<Value,Error>{
  if let Some(kind)=self.scalar_kind(reg){
   Ok(kind.value(self.slot(reg)?.word))
  }else{Ok(self.machine.read(reg)?)}
 }
 /// Populate the shared Machine's Value slots only for operands of a generic
 /// operation. The inline slot remains authoritative for every scalar.
 fn materialize(&mut self,registers:impl IntoIterator<Item=Reg>)->Result<(),Error>{
  if self.inline_scalars&&self.prepared.bundles.is_some(){
   for reg in registers{
    if let Some(kind)=self.scalar_kind(reg){
     self.machine.registers[reg.0]=Some(kind.value(self.slot(reg)?.word));
    }
   }
  }
  Ok(())
 }
 fn slot(&self,reg:Reg)->Result<&RegisterSlot,Error>{
  let reg=if self.inline_scalars&&self.prepared.bundles.is_some(){self.prepared.registers.get(reg)}else{reg};
  self.slots.get(reg.0).filter(|slot|slot.bytes!=0).ok_or_else(||unavailable_register(reg))
 }
 fn get(&self,reg:Reg)->Result<Metric,Error>{
  let slot=self.slot(reg)?;
  Ok(Metric{bytes:slot.bytes,work:if self.scalar_kind(reg).is_some(){1}else{slot.word}})
 }
 fn refresh(&mut self,registers:impl IntoIterator<Item=Reg>)->Result<(),Error>{
  for reg in registers{
   if let Some(kind)=self.scalar_kind(reg){
    let value=self.machine.registers[reg.0].take()
     .ok_or_else(||Error::InvalidPlan("defined scalar register unavailable".into()))?;
    self.slots[self.prepared.registers.get(reg).0]=Self::scalar_slot(kind,&value)?;
    continue;
   }
   let cost=typed_metric(self.machine.read_ref(reg)?,&self.prepared.function.kinds[reg.0])?;
   let old=self.slots[reg.0];
   self.bytes-=old.bytes.saturating_sub(size_of::<Value>());
   self.bytes=add(self.bytes,cost.bytes-size_of::<Value>())?;
   self.slots[reg.0]=RegisterSlot{bytes:cost.bytes,word:cost.work};
  }
  Ok(())
 }
 /// Retire the accounting of a register whose value an operation consumed.
 fn release(&mut self,reg:Reg){
  let slot=std::mem::take(&mut self.slots[reg.0]);
  self.bytes-=slot.bytes.saturating_sub(size_of::<Value>());
 }
 fn take(&mut self,reg:Reg)->Result<(Value,Metric),Error>{
  // The ownership plan moves only owned (non-copy) registers. Scalar slots are copied.
  let value=self.machine.registers[reg.0].take()
   .ok_or_else(||Error::InvalidPlan("moved register unavailable".into()))?;
  let slot=std::mem::take(&mut self.slots[reg.0]);
  let cost=Metric{bytes:slot.bytes,work:slot.word};
  self.bytes-=cost.bytes-size_of::<Value>();
  Ok((value,cost))
 }
 fn put(&mut self,reg:Reg,value:Value,cost:Metric)->Result<(),Error>{
  let old=self.slots[reg.0];
  self.bytes-=old.bytes.saturating_sub(size_of::<Value>());
  self.bytes=add(self.bytes,cost.bytes-size_of::<Value>())?;
  self.store(reg,value,cost)
 }
 fn transfer_phis(&mut self,edge:&PhiEdge)->Result<(),Error>{
  let group=&edge.assignments;
  if edge.requires_staging{
   self.stage_phis(group)?;
  }else{
   // These destinations are disjoint from the incoming registers, so each
   // transfer can commit directly. The plan still accounts for parallel scratch.
   for phi in group.iter().filter(|phi|phi.source!=phi.dest){
    let (source,dest)=(phi.source.0,phi.dest.0);
    if self.scalar_kind(phi.dest).is_some(){
     let source=self.prepared.registers.get(phi.source).0;
     let dest=self.prepared.registers.get(phi.dest).0;
     self.slots[dest]=self.slots[source];
     continue;
    }
    let previous=self.slots[dest].bytes.saturating_sub(size_of::<Value>());
    match phi.transfer{
     Transfer::Move=>{
      if self.machine.registers[source].is_none(){return Err(Error::InvalidPlan("moved register unavailable".into()));}
      self.machine.registers.swap(source,dest);
      self.machine.registers[source]=None;
      self.slots[dest]=std::mem::take(&mut self.slots[source]);
      self.bytes-=previous;
     }
     Transfer::Copy=>{
      let value=match self.machine.read_ref(phi.source)?{
       Value::U64(value)=>Value::U64(*value),
       Value::I64(value)=>Value::I64(*value),
       Value::Bool(value)=>Value::Bool(*value),
       value=>value.clone(),
      };
      self.machine.registers[dest]=Some(value);
      self.slots[dest]=self.slots[source];
      self.bytes=add(self.bytes-previous,self.slots[dest].bytes-size_of::<Value>())?;
     }
    }
   }
  }
  self.machine.cursor.entered=true;
  self.machine.cursor.next_op=group.len();
  Ok(())
 }
 /// Stage overlapping Phi assignments before overwriting any destination.
 fn stage_phis(&mut self,group:&[Phi])->Result<(),Error>{
  let mut stack=[const{None};4];
  let mut heap=Vec::new();
  let staged=if let Some(slots)=stack.get_mut(..group.len()){slots}else{
   heap.try_reserve_exact(group.len()).map_err(|_|Error::MemoryExceeded)?;
   heap.resize_with(group.len(),||None);
   &mut heap
  };
  for (slot,phi) in staged.iter_mut().zip(group){
   if phi.source==phi.dest{continue;}
   let (value,cost)=match phi.transfer{
    Transfer::Move=>self.take(phi.source)?,
    Transfer::Copy=>(self.read_value(phi.source)?,self.get(phi.source)?),
   };
   *slot=Some((phi.dest,value,cost));
  }
  for (dest,value,cost) in staged.iter_mut().filter_map(Option::take){self.put(dest,value,cost)?;}
  Ok(())
 }
}
/// Cancellation and deadlines are sampled at this stride rather than polled on
/// every dispatched operation. BEAM never reads a clock in its inner loop; it
/// counts reductions and lets the scheduler decide when to look.
const CONTROL_INTERVAL:u32=1024;
struct Runner<'a>{
 program:&'a Program,options:Options,prepaid:bool,checks:u32,frames:Vec<Frame<'a>>,live_bytes:usize,
 session:Option<&'a SessionProgram>,allow_native_callees:bool,caller_prefix:Vec<crate::owned_async::FrameLocation>,retained:Vec<Value>,retained_bytes:usize,
 output:Vec<u8>,stats:Stats,spare:FrameBuffers,
 exc_class:Option<celc_mir::atom::AtomId>,exc_reason:Option<celc_mir::atom::AtomId>,exc_trace:String,
}
impl<'a> Runner<'a>{
 fn control(&self)->Result<(),Error>{
  self.options.check_control()
 }
 fn charge(&mut self,work:u64)->Result<(),Error>{
  self.stats.fuel_used=self.stats.fuel_used.saturating_add(work);
  Ok(())
 }
 /// Sample cancellation and deadline once per control interval.
 fn tick(&mut self)->Result<(),Error>{
  self.checks-=1;
  if self.checks>0{return Ok(());}
  self.checks=CONTROL_INTERVAL;
  self.control()
 }
 fn memory(&mut self,extra:usize)->Result<(),Error>{
  let total=add(add(add(self.live_bytes,self.retained_bytes)?,self.output.len())?,extra)?;
  if total>self.options.max_memory_bytes{return Err(Error::MemoryExceeded);}
  self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(total);Ok(())
 }
 fn preflight(&mut self,inputs:Metric,growth:usize)->Result<(),Error>{
  // Shared Machine operations may clone inputs, validate an output and build
  // a temporary result/hash index. Reserve a deliberately conservative bound.
  if !self.prepaid { self.charge(inputs.work.saturating_mul(4).saturating_add(1))?; }
  self.memory(add(mul(inputs.bytes,4)?,growth)?)
 }
 fn input(&self,registers:impl IntoIterator<Item=Reg>)->Result<Metric,Error>{
  let frame=self.frames.last().ok_or_else(||Error::InvalidPlan("missing frame".into()))?;
  let mut total=Metric::default();
  for reg in registers{let cost=frame.get(reg)?;total.bytes=add(total.bytes,cost.bytes)?;total.work=work_add(total.work,cost.work)?;}
  Ok(total)
 }
 fn refresh(&mut self,registers:impl IntoIterator<Item=Reg>)->Result<(),Error>{
  self.settle(None,registers)
 }
 fn settle(&mut self,consumed:Option<Reg>,registers:impl IntoIterator<Item=Reg>)->Result<(),Error>{
  let frame=self.frames.last_mut().ok_or_else(||Error::InvalidPlan("missing frame".into()))?;
  let before=frame.bytes;
  if let Some(reg)=consumed{frame.release(reg);}
  frame.refresh(registers)?;
  let after=frame.bytes;
  self.live_bytes=self.live_bytes.saturating_sub(before);
  self.live_bytes=add(self.live_bytes,after)?;
  // A frame that shrank cannot exceed a budget that already admitted its peak,
  // so the shared memory check only runs when this operation grew the frame.
  if after>before{return self.memory(0);}
  Ok(())
 }
 fn push(&mut self,frame:Frame<'a>)->Result<(),Error>{
  self.live_bytes=add(self.live_bytes,frame.bytes)?;self.memory(0)?;
  self.frames.push(frame);self.stats.max_depth=self.stats.max_depth.max(self.frames.len());Ok(())
 }
 fn start(&mut self,entry:&str,parameters:&[Value],inline_scalars:bool)->Result<(),Error>{
  self.control()?;
  let function=self.program.function(entry).ok_or_else(||Error::InvalidPlan(format!("unknown entry {entry}")))?;
  if parameters.len()!=function.function.signature.parameters.len(){return Err(Error::InvalidValue("entry parameter count mismatch".into()));}
  if self.options.max_depth==0{return Err(Error::DepthExceeded);}
  let mut input=Metric::default();
  for (value,shape) in parameters.iter().zip(&function.function.signature.parameters){
   shape.validate_value(value).map_err(|e|Error::InvalidValue(e.0))?;
   let cost=metric(value)?;input.bytes=add(input.bytes,cost.bytes)?;input.work=work_add(input.work,cost.work)?;
  }
  // Host input copies precede the first guest reduction.
  if self.session.is_none() && self.stats.backend=="cranelift-jit"
   && function.compiled.get().and_then(|r|r.as_ref().ok()).is_some_and(|body|body.ordinary){
   self.charge(input.work.saturating_mul(4))?;
   self.memory(add(mul(input.bytes,4)?,Frame::storage(&function.function)?)?)?;
  }else{self.preflight(input,Frame::storage(&function.function)?)?;}
  let frame=Frame::new(function,parameters.iter().cloned().map(Ok),None,
   Arc::clone(&self.program.pin),FrameBuffers::default(),inline_scalars)?;
  self.push(frame)
 }
 fn format_current_stacktrace(&self)->String{
  let count=self.frames.len();
  let mut locations:Vec<_>=self.caller_prefix.clone();
  locations.extend(self.frames.iter().enumerate().skip(count.saturating_sub(64)).map(|(i,frame)|{
   let m=&frame.machine;
   let op=if i+1<count{m.cursor.next_op.saturating_sub(1)}else{m.cursor.next_op};
   let loc=m.function.location(m.cursor.block,op);
   crate::owned_async::FrameLocation{
    function:crate::service_events::clipped(&m.function.name,512),segment:0,waiting_for:None,
    block:Some(m.cursor.block),operation:Some(m.cursor.next_op),
    precision:if i+1<count{"continuation"}else{"interpreter"},
    file:m.function.file.clone(),line:loc.map(|l|l.line),column:loc.map(|l|l.column),
   }
  }));
  if locations.len()>64{locations.drain(..locations.len()-64);}
  crate::owned_async::format_stacktrace(&locations)
 }
 pub(super) fn try_catch_error(&mut self,err:&Error)->Result<bool,Error>{
  use celc_mir::atom::AtomId;
  let (cls_atom,rsn_atom,is_existing_exc)=match err{
   Error::Runtime(Fault::Arithmetic)=>(AtomId::from("error"),AtomId::from("badarith"),false),
   Error::Runtime(Fault::WrongVariant)=>(AtomId::from("error"),AtomId::from("case_clause"),false),
   Error::Runtime(Fault::ExplicitTrap)=>(AtomId::from("error"),AtomId::from("assert"),false),
   Error::DepthExceeded=>(AtomId::from("error"),AtomId::from("system_limit"),false),
   Error::InvalidValue(msg)=>{
    let rsn=if msg.contains("out of bounds")||msg.contains("sequence index"){"bounds"}else{"badarg"};
    (AtomId::from("error"),AtomId::from(rsn),false)
   }
   Error::Runtime(Fault::Exception{class,reason})=>{
    let ca=AtomId::try_intern(class).map_err(|_|Error::MemoryExceeded)?;
    let ra=AtomId::try_intern(reason).map_err(|_|Error::MemoryExceeded)?;
    (ca,ra,true)
   }
   Error::InvalidPlan(_)|Error::MemoryExceeded|Error::OutputExceeded
    |Error::Cancelled|Error::DeadlineExceeded|Error::ShutdownTimeout
    |Error::Runtime(_)=>return Ok(false),
  };
  let target_depth=self.frames.iter().rposition(|frame|{
   frame.prepared.function.blocks.get(frame.machine.cursor.block).and_then(|b|b.fault_target).is_some()
  });
  let Some(target_idx)=target_depth else{return Ok(false);};
  let keep_trace=is_existing_exc&&self.exc_class==Some(cls_atom)&&self.exc_reason==Some(rsn_atom)&&!self.exc_trace.is_empty();
  if !keep_trace{
   self.exc_trace=self.format_current_stacktrace();
  }
  self.exc_class=Some(cls_atom);
  self.exc_reason=Some(rsn_atom);
  while self.frames.len()>target_idx+1{
   let mut popped=self.frames.pop().unwrap();
   self.live_bytes=self.live_bytes.saturating_sub(popped.bytes);
   self.spare=popped.recycle();
  }
  let frame=self.frames.last_mut().unwrap();
  // Reconcile any register slot whose Value was moved out by a failing op before faulting.
  let before_bytes=frame.bytes;
  for r in 0..frame.prepared.function.kinds.len(){
   if frame.scalar_kind(Reg(r)).is_none()&&frame.machine.registers[r].is_none()&&frame.slots[r].bytes!=0{
    frame.release(Reg(r));
   }
  }
  if frame.bytes<=before_bytes{
   self.live_bytes=self.live_bytes.saturating_sub(before_bytes-frame.bytes);
  }
  frame.scalar_validated=None;
  let ft=frame.prepared.function.blocks[frame.machine.cursor.block].fault_target.expect("verified fault_target");
  frame.machine.jump(ft.0)?;
  Ok(true)
 }
 fn execute(&mut self,entry:&str,parameters:&[Value])->Result<Option<Value>,Error>{
  self.start(entry,parameters,true)?;
  let interruptible=self.options.cancel.is_some()||self.options.deadline.is_some();
  loop{
   let step_res:Result<Option<Option<Value>>,Error>=(||{
   if interruptible{self.tick()?;}
   let frame=self.frames.last().unwrap();
   let prepared=frame.prepared;
   let mut cursor=frame.machine.cursor;
   if !interruptible&&!cursor.entered{
    if let Some(jumps)=prepared.flow.empty_jumps(cursor.block){
     let base=add(add(self.live_bytes,self.retained_bytes)?,self.output.len())?;
     if base<=self.options.max_memory_bytes{
      self.charge(jumps.fuel)?;
      self.memory(0)?;
      self.stats.steps=self.stats.steps.saturating_add(jumps.fuel);
      cursor=jumps.cursor;
      self.frames.last_mut().unwrap().machine.cursor=cursor;
     }
    }
   }
   let block=&prepared.function.blocks[cursor.block];
   if !cursor.entered{
    if !matches!(block.operations.first(),Some(Op::Phi{..})){
     self.charge(1)?;
     self.memory(0)?;
     self.stats.steps=self.stats.steps.saturating_add(1);
     self.frames.last_mut().unwrap().machine.cursor.entered=true;
    }else if let Some(phi)=cursor.predecessor.and_then(|from|prepared.flow.scalar_phi(cursor.block,from)){
     self.enter_scalar_phi(phi)?;
    }else if let Some(edge)=prepared.vectors.as_ref().zip(cursor.predecessor)
     .and_then(|(vectors,from)|vectors.phi_edge(cursor.block,from)){
     self.enter_vector_edge(edge)?;
    }else{
     self.enter_phis(&block.operations,cursor.predecessor)?;
    }
    if interruptible{return Ok(None);}
    cursor=self.frames.last().unwrap().machine.cursor;
   }
   if self.execute_bundle(cursor.block,cursor.next_op,interruptible)?{return Ok(None);}
   if let Some(op)=block.operations.get(cursor.next_op){
    if let Op::Call{args,..}|Op::CallUnit{args,..}=op{
     let dest=if let Op::Call{dest,..}=op{Some(*dest)}else{None};
     let target=prepared.calls[cursor.block][cursor.next_op].expect("verified call target");
     self.call(target,args,dest)?;
     return Ok(None);
    }
    if let Op::VecPush{dest,source,value}=op{
     if prepared.vectors.as_ref()
      .is_some_and(|plan|plan.moves_push_source(cursor.block,cursor.next_op)){
      self.push_vector(*dest,*source,*value)?;
      self.stats.steps=self.stats.steps.saturating_add(1);
      self.frames.last_mut().unwrap().machine.cursor.next_op+=1;
      return Ok(None);
     }
    }
    let consumed=prepared.vectors.as_ref()
     .filter(|plan|plan.moves_update_source(cursor.block,cursor.next_op))
     .and_then(|_|updated_source(op));
    if let (Some(source),Op::BinaryPush{dest,value,..})=(consumed,op){
     self.push_binary(*dest,source,*value)?;
     return Ok(None);
    }
    if let Op::MapGet{dest,source,key}=op{
     self.map_get(*dest,*source,*key)?;
     return Ok(None);
    }
    if let (Some(source),Op::MapPut{dest,key,value,..})=(consumed,op){
     self.map_put_moving(*dest,source,*key,*value)?;
     return Ok(None);
    }
    if let (Some(source),Op::MapRemove{dest,updated,key,..})=(consumed,op){
     self.map_remove_moving(*dest,*updated,source,*key)?;
     return Ok(None);
    }
    if let (Some(source),Op::WithIndex{dest,index,value,..})=(consumed,op){
     self.with_index_moving(*dest,source,*index,*value)?;
     return Ok(None);
    }
    self.frames.last_mut().unwrap().materialize(operand_iter(op))?;
    if let Some(source)=consumed{
     self.preflight_update(op,source)?;
    }else{
     let inputs=self.operation_inputs(op)?;
     let growth=self.growth(op)?;
     self.preflight(inputs,growth)?;
    }
    self.stats.steps=self.stats.steps.saturating_add(1);
    let machine=&mut self.frames.last_mut().unwrap().machine;
    machine.operation_moving(op,consumed.is_some())?;
    machine.cursor.next_op+=1;
    self.settle(consumed,nested::defined_register_iter(op))?;
   }else{
    let exit=block.exit.as_ref().ok_or_else(||Error::InvalidPlan("unterminated block".into()))?;
    let exit_input=match exit{Exit::Return(reg)=>Some(*reg),Exit::Branch{condition,..}=>Some(*condition),_=>None};
    self.preflight_exit(exit_input,matches!(exit,Exit::Return(_)|Exit::ReturnUnit),cursor.block)?;
    self.stats.steps=self.stats.steps.saturating_add(1);
    match exit{
     Exit::Return(reg)=>{
      if self.finish_scalar(*reg)?{return Ok(None);}
      let frame=self.frames.last_mut().unwrap();
      let value=if frame.scalar_kind(*reg).is_some(){frame.read_value(*reg)?}else{
       frame.machine.registers[reg.0].take().ok_or_else(||Error::InvalidPlan("return register unavailable".into()))?
      };
      if let Some(reply)=self.finish(Some(value))?{self.control()?;return Ok(Some(reply));}
     }
     Exit::ReturnUnit=>if let Some(reply)=self.finish(None)?{self.control()?;return Ok(Some(reply));},
     Exit::Jump(to)=>self.frames.last_mut().unwrap().machine.jump(to.0)?,
     Exit::Branch{condition,yes,no}=>{
      let Value::Bool(test)=self.frames.last().unwrap().read_value(*condition)? else{
       return Err(Error::InvalidPlan("non-bool branch".into()));
      };
      let target=if test{yes.0}else{no.0};self.frames.last_mut().unwrap().machine.jump(target)?;
     }
     Exit::Trap=>return Err(Error::Runtime(Fault::ExplicitTrap)),
     Exit::ReturnCaptured{..}=>return Err(Error::InvalidPlan("Actor return in ordinary function".into())),
    }
   }
   Ok(None)
   })();
   match step_res{
    Ok(Some(reply))=>return Ok(reply),
    Ok(None)=>{}
    Err(err)=>{
     if self.try_catch_error(&err)?{continue;}
     return Err(err);
    }
   }
  }
 }
 fn enter_scalar_phi(&mut self,phi:&ScalarPhi)->Result<(),Error>{
  self.charge(phi.fuel)?;
  self.memory(phi.scratch)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let frame=self.frames.last_mut().unwrap();
  phi.apply(&mut frame.slots);
  frame.machine.cursor.entered=true;
  frame.machine.cursor.next_op=phi.count;
  Ok(())
 }
 fn enter_phis(&mut self,operations:&[Op],predecessor:Option<usize>)->Result<(),Error>{
  let previous=predecessor.ok_or_else(||Error::InvalidPlan("Phi has no predecessor".into()))?;
  let mut sources=Vec::new();let mut targets=Vec::new();
  for op in operations{
   let Op::Phi{dest,sources:incoming}=op else{break};
   let source=incoming.iter().find(|(pred,_)|pred.0==previous)
    .ok_or_else(||Error::InvalidPlan("missing Phi predecessor".into()))?.1;
   sources.push(source);targets.push(*dest);
  }
  self.preflight(self.input(sources.iter().copied())?,mul(targets.len(),size_of::<Value>())?)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let frame=self.frames.last_mut().unwrap();
  frame.materialize(sources)?;
  frame.machine.enter()?;
  self.refresh(targets)
 }
 fn execute_bundle(&mut self,block:usize,operation:usize,interruptible:bool)->Result<bool,Error>{
  let frame=self.frames.last_mut().unwrap();
  let Some(plan)=frame.prepared.bundles.as_ref()else{return Ok(false);};
  let Some(mut bundle)=plan.get(block,operation)else{return Ok(false);};
  let base=add(add(self.live_bytes,self.retained_bytes)?,self.output.len())?;
  let Some(room)=self.options.max_memory_bytes.checked_sub(base)else{return Ok(false);};
  if bundle.scratch>room{
   return Ok(false);
  }
  let mut spent:u64=0;
  let mut steps=0;
  let mut scratch=0;
  let mut followed=0;
  let result=loop{
   let completed=bundle.execute(&mut frame.machine,&mut frame.slots);
   spent=spent.saturating_add(completed.fuel);
   steps+=completed.steps;
   scratch=scratch.max(completed.scratch);
   if completed.result.is_err(){break completed.result;}
   let cursor=frame.machine.cursor;
   if cursor.entered||followed==31{break Ok(());}
   let target=&frame.prepared.function.blocks[cursor.block];
   let phi=if matches!(target.operations.first(),Some(Op::Phi{..})){
    let Some(phi)=cursor.predecessor.and_then(|from|frame.prepared.flow.scalar_phi(cursor.block,from))
     else{break Ok(());};
    Some(phi)
   }else{None};
   let (op,entry_fuel,entry_scratch)=phi.map_or((0,1,0),|phi|(phi.count,phi.fuel,phi.scratch));
   let Some(next)=plan.get(cursor.block,op)else{break Ok(());};
   if entry_scratch.max(next.scratch)>room{break Ok(());}
   if interruptible{
    // The dispatch loop polls before the first bundle. Poll again at every
    // chained edge, before committing the next entry and its accounting.
    if let Err(error)=self.options.check_control(){break Err(error);}
   }
   if let Some(phi)=phi{phi.apply(&mut frame.slots);}
   frame.machine.cursor.entered=true;
   frame.machine.cursor.next_op=op;
   spent=spent.saturating_add(entry_fuel);
   steps+=1;
   scratch=scratch.max(entry_scratch);
   bundle=next;
   followed+=1;
  };
  self.stats.fuel_used=self.stats.fuel_used.saturating_add(spent);
  self.stats.steps=self.stats.steps.saturating_add(steps);
  self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(base+scratch);
  result?;
  Ok(true)
 }
 fn preflight_vector_edge(&mut self,edge:&PhiEdge)->Result<(),Error>{
  let group=&edge.assignments;
  let frame=self.frames.last().unwrap();
  let mut inputs=Metric::default();
  for phi in group.iter().filter(|phi|phi.source!=phi.dest){
   match phi.transfer{
    Transfer::Move=>inputs.work=work_add(inputs.work,1)?,
    Transfer::Copy=>{
     let cost=frame.get(phi.source)?;
     inputs.bytes=add(inputs.bytes,cost.bytes)?;
     inputs.work=work_add(inputs.work,cost.work)?;
    }
   }
  }
  self.preflight(inputs,mul(group.len(),VECTOR_PHI_SLOT_BYTES)?)
 }
 fn enter_vector_edge(&mut self,edge:&PhiEdge)->Result<(),Error>{
  self.preflight_vector_edge(edge)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let frame=self.frames.last_mut().unwrap();
  let before=frame.bytes;
  frame.transfer_phis(edge)?;
  self.live_bytes=add(self.live_bytes-before,frame.bytes)?;
  self.memory(0)
 }
 fn operation_inputs(&self,op:&Op)->Result<Metric,Error>{
  let frame=self.frames.last().unwrap();
  let machine=&frame.machine;
  match op{
   Op::Const{value,..}=>metric(value),
   Op::MapGet{source,key,..}=>{
    let Value::Map(entries)=machine.read_ref(*source)? else{
     return Err(Error::InvalidPlan("lookup requires Map".into()));
    };
    let (value,probes)=entries.lookup_work(machine.read_ref(*key)?);
    let key=self.input([*key])?;
    let value=value.map(metric).transpose()?.unwrap_or_default();
    Ok(Metric{bytes:add(key.bytes,value.bytes)?,work:work_add(value.work,
     key.work.saturating_mul(probes.max(1) as u64))?})
   }
   Op::Index{source,index,..} if matches!(machine.function.kinds[source.0],ValueShape::Map(_))=>{
    let Value::Map(entries)=machine.read_ref(*source)? else{unreachable!("checked Map")};
    let index=machine.sequence_index(*index)?;
    let (key,value)=entries.at(index)
     .ok_or_else(||Error::InvalidValue("map generator index out of bounds".into()))?;
    let key=metric(key)?;let value=metric(value)?;
    Ok(Metric{bytes:add(key.bytes,value.bytes)?,work:work_add(work_add(key.work,value.work)?,entries.ordinal_work() as u64)?})
   }
   Op::Index{source,index,..} if matches!(machine.function.kinds[source.0],ValueShape::Vector(_))=>{
    let Value::Vector{elements,..}=machine.read_ref(*source)? else{unreachable!("checked Vec")};
    let index=machine.sequence_index(*index)?;
    let selected=elements.get(index)
     .ok_or_else(||Error::InvalidValue("sequence index out of bounds".into()))?;
    let cost=metric(selected)?;
    Ok(Metric{bytes:add(cost.bytes,size_of::<Value>())?,work:work_add(cost.work,1)?})
   }
   Op::Len{source,..}|Op::Capacity{source,..}
    if matches!(machine.function.kinds[source.0],ValueShape::Vector(_)|ValueShape::Map(_))=>
     Ok(Metric{bytes:size_of::<Value>(),work:1}),
   // These reads borrow the buffer. Keep the memory reservation from the
   // cached slots, but bill only the constant work of accessing them.
   Op::Index{source,index,..} if matches!(machine.function.kinds[source.0],ValueShape::Binary)=>
    Ok(Metric{bytes:add(frame.slot(*source)?.bytes,frame.slot(*index)?.bytes)?,work:2}),
   Op::Len{source,..} if matches!(machine.function.kinds[source.0],ValueShape::Binary)=>
    Ok(Metric{bytes:frame.slot(*source)?.bytes,work:1}),
   _=>self.input(operand_iter(op)),
  }
 }
 /// An update that consumes its source neither copies nor revalidates it.
 /// Other operands are still copied; linear scans and shifts are charged per
 /// element, and an append that may reallocate reserves the source's storage.
 fn preflight_update(&mut self,op:&Op,source:Reg)->Result<(),Error>{
  let inputs=self.input(operand_iter(op).filter(|reg|*reg!=source))?;
  let frame=self.frames.last().unwrap();
  let held=frame.get(source)?;
  if let Op::MapPut{key,..}|Op::MapRemove{key,..}=op{
   let Value::Map(entries)=frame.machine.read_ref(source)? else{
    return Err(Error::InvalidPlan("update requires Map".into()));
   };
   let work=entries.update_work(frame.machine.read_ref(*key)?,matches!(op,Op::MapPut{..}));
   let storage=if work.allocates{add(mul(entries.storage_bytes(),3)?,2048)?}else{0};
   let removed=if matches!(op,Op::MapRemove{..}){
    work.value.map(metric).transpose()?.unwrap_or_default().bytes
   }else{0};
   let probe_work=(work.probes as u64).saturating_mul(frame.get(*key)?.work);
   let work=work_add(probe_work,if work.rebuild{held.work}else{0})?;
   self.preflight(inputs,add(self.growth(op)?,add(storage,removed)?)?)?;
   return self.charge(work);
  }
  let len=match frame.machine.read_ref(source)?{
   Value::Vector{elements,..}=>elements.len(),
   Value::Array(elements)|Value::Slice(elements)=>elements.len(),
   Value::Bytes(bytes)=>bytes.len(),
   Value::Text(text)=>text.len(),
   _=>0,
  };
  let (scanned,grows)=match op{
   Op::VecInsert{..}=>(len,true),
   Op::VecRemove{..}|Op::VecReverse{..}=>(len,false),
   Op::VecPush{..}|Op::VecReserve{..}|Op::VecExtend{..}|Op::BinaryPush{..}|Op::BinaryConcat{..}|Op::TextConcat{..}=>(0,true),
   _=>(0,false),
  };
  let growth=add(self.growth(op)?,if grows{held.bytes}else{0})?;
  self.preflight(inputs,growth)?;
  self.charge(scanned as u64)
 }
 fn push_binary(&mut self,dest:Reg,source:Reg,value:Reg)->Result<(),Error>{
  let frame=self.frames.last_mut().unwrap();
  frame.materialize([value])?;
  let byte_cost=frame.get(value)?;
  // Same reservation as a generic update with one destination and a
  // potentially reallocating source. Keep it even when spare capacity exists.
  let growth=add(size_of::<Value>()*8,frame.get(source)?.bytes)?;
  self.preflight(byte_cost,growth)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let machine=&mut self.frames.last_mut().unwrap().machine;
  machine.push_binary(dest,source,value,true)?;
  machine.cursor.next_op+=1;
  self.settle(Some(source),[dest])
 }
 fn push_vector(&mut self,dest:Reg,source:Reg,value:Reg)->Result<(),Error>{
  let frame=self.frames.last().unwrap();
  let Value::Vector{elements,capacity}=frame.machine.read_ref(source)? else{
   return Err(Error::InvalidPlan("append requires Vec".into()));
  };
  let old_cost=frame.get(source)?;
  let element_cost=frame.get(value)?;
  let len=elements.len();
  let needed=add(len,1)?;
  let logical=frame.machine.grown_capacity(source,*capacity,needed)?;
  let allocate=elements.capacity()<needed;
  let physical=if allocate{elements.capacity().saturating_mul(2).max(4).max(needed).min(logical)}
   else{elements.capacity()};
  let growth=if allocate{mul(physical,size_of::<Value>())?}else{0};
  let old_slots=mul((*capacity).max(elements.capacity()),size_of::<Value>())?;
  let work=work_add(element_cost.work,if allocate{len as u64}else{0})?;
  self.preflight(Metric{bytes:element_cost.bytes,work},growth)?;

  let frame=self.frames.last_mut().unwrap();
  let before=frame.bytes;
  let element=frame.read_value(value)?;
  let (Value::Vector{mut elements,..},_)=frame.take(source)? else{unreachable!("checked Vec")};
  if allocate{
   elements.make_mut().try_reserve_exact(physical-len).map_err(|_|Error::MemoryExceeded)?;
  }
  elements.push(element);
  let slots=mul(logical.max(elements.capacity()),size_of::<Value>())?;
  let bytes=add(add(old_cost.bytes-old_slots,slots)?,element_cost.bytes-size_of::<Value>())?;
  let cost=Metric{bytes,work:work_add(old_cost.work,element_cost.work)?};
  // Existing elements and the appended value are already typed and validated.
  frame.put(dest,Value::Vector{elements,capacity:logical},cost)?;
  self.live_bytes=add(self.live_bytes-before,frame.bytes)?;
  self.memory(0)
 }
 fn map_get(&mut self,dest:Reg,source:Reg,key:Reg)->Result<(),Error>{
  self.frames.last_mut().unwrap().materialize([source,key])?;
  let key_cost=self.input([key])?;
  let (inputs,result_val,result_cost)={
   let frame=self.frames.last().unwrap();
   let Value::Map(entries)=frame.machine.read_ref(source)? else{
    return Err(Error::InvalidPlan("lookup requires Map".into()));
   };
   let (found,probes)=entries.lookup_work(frame.machine.read_ref(key)?);
   let (val_metric,out_val)=match found{
    Some(v)=>{
     let m=metric(v)?;
     let cloned=v.clone();
     let cm=metric(&cloned)?;
     (m,(Value::Some(Box::new(cloned)),Metric{bytes:add(size_of::<Value>(),cm.bytes)?,work:work_add(1,cm.work)?}))
    }
    None=>(Metric::default(),(Value::None,Metric{bytes:size_of::<Value>(),work:1})),
   };
   let inputs=Metric{
    bytes:add(key_cost.bytes,val_metric.bytes)?,
    work:val_metric.work.saturating_add(key_cost.work.saturating_mul(probes.max(1) as u64)),
   };
   (inputs,out_val.0,out_val.1)
  };
  self.preflight(inputs,size_of::<Value>()*8)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let frame=self.frames.last_mut().unwrap();
  let before=frame.bytes;
  frame.put(dest,result_val,result_cost)?;
  frame.machine.cursor.next_op+=1;
  self.live_bytes=add(self.live_bytes-before,frame.bytes)?;
  if frame.bytes>before{return self.memory(0);}
  Ok(())
 }
 fn map_put_moving(&mut self,dest:Reg,source:Reg,key:Reg,value:Reg)->Result<(),Error>{
  self.frames.last_mut().unwrap().materialize([source,key,value])?;
  let inputs=self.input([key,value])?;
  let (position,slot,old_storage,old_val_metric,storage_growth,probe_work,held)={
   let frame=self.frames.last().unwrap();
   let held=frame.get(source)?;
   let Value::Map(entries)=frame.machine.read_ref(source)? else{
    return Err(Error::InvalidPlan("update requires Map".into()));
   };
   let work=entries.update_work(frame.machine.read_ref(key)?,true);
   let old_val_metric=work.value.map(metric).transpose()?;
   let storage_growth=if work.allocates{add(mul(entries.storage_bytes(),3)?,2048)?}else{0};
   let probe_work=(work.probes as u64).saturating_mul(frame.get(key)?.work);
   let total_work=work_add(probe_work,if work.rebuild{held.work}else{0})?;
   (work.position,work.slot,entries.storage_bytes(),old_val_metric,storage_growth,total_work,held)
  };
  self.preflight(inputs,add(size_of::<Value>()*8,storage_growth)?)?;
  self.charge(probe_work)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let frame=self.frames.last_mut().unwrap();
  let before=frame.bytes;
  let k=frame.read_value(key)?;
  let v=frame.read_value(value)?;
  let new_v_metric=metric(&v)?;
  let new_k_metric=if old_val_metric.is_none(){Some(metric(&k)?)}else{None};
  let (Value::Map(mut entries),_)=frame.take(source)? else{unreachable!("checked Map")};
  entries.put_probed(k,v,position,slot);
  let dest_shape=&frame.prepared.function.kinds[dest.0];
  let new_val=Value::Map(entries);
  dest_shape.validate_built_value(&new_val).map_err(|e|Error::InvalidValue(e.0))?;
  let new_storage=match &new_val{Value::Map(m)=>m.storage_bytes(),_=>0};
  let slot_size=size_of::<Value>();
  let (new_bytes,new_work)=match old_val_metric{
   Some(old_v)=>{
    let bytes=add(held.bytes.saturating_sub(old_storage).saturating_sub(old_v.bytes-slot_size),add(new_storage,new_v_metric.bytes-slot_size)?)?;
    let work=work_add(held.work.saturating_sub(old_v.work),new_v_metric.work)?;
    (bytes,work)
   }
   None=>{
    let new_k=new_k_metric.unwrap();
    let bytes=add(held.bytes.saturating_sub(old_storage),add(new_storage,add(new_k.bytes-slot_size,new_v_metric.bytes-slot_size)?)?)?;
    let work=work_add(held.work,work_add(new_k.work,new_v_metric.work)?)?;
    (bytes,work)
   }
  };
  frame.put(dest,new_val,Metric{bytes:new_bytes,work:new_work})?;
  frame.machine.cursor.next_op+=1;
  self.live_bytes=add(self.live_bytes-before,frame.bytes)?;
  if frame.bytes>before{return self.memory(0);}
  Ok(())
 }
 fn map_remove_moving(&mut self,dest:Reg,updated:Reg,source:Reg,key:Reg)->Result<(),Error>{
  self.frames.last_mut().unwrap().materialize([source,key])?;
  let inputs=self.input([key])?;
  let (position,slot,old_storage,old_key_metric,old_val_metric,storage_growth,probe_work,held)={
   let frame=self.frames.last().unwrap();
   let held=frame.get(source)?;
   let Value::Map(entries)=frame.machine.read_ref(source)? else{
    return Err(Error::InvalidPlan("update requires Map".into()));
   };
   let work=entries.update_work(frame.machine.read_ref(key)?,false);
   let old_val_metric=work.value.map(metric).transpose()?;
   let old_key_metric=if old_val_metric.is_some(){Some(metric(frame.machine.read_ref(key)?)?)}else{None};
   let storage_growth=if work.allocates{add(mul(entries.storage_bytes(),3)?,2048)?}else{0};
   let removed_bytes=old_val_metric.map_or(0,|m|m.bytes);
   let probe_work=(work.probes as u64).saturating_mul(frame.get(key)?.work);
   let total_work=work_add(probe_work,if work.rebuild{held.work}else{0})?;
   (work.position,work.slot,entries.storage_bytes(),old_key_metric,old_val_metric,add(storage_growth,removed_bytes)?,total_work,held)
  };
  self.preflight(inputs,add(size_of::<Value>()*8,storage_growth)?)?;
  self.charge(probe_work)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let frame=self.frames.last_mut().unwrap();
  let before=frame.bytes;
  let (Value::Map(mut entries),_)=frame.take(source)? else{unreachable!("checked Map")};
  let removed=entries.remove_probed(position,slot);
  let new_storage=entries.storage_bytes();
  let (out_val,out_cost,new_bytes,new_work)=match (removed,old_key_metric,old_val_metric){
   (Some(v),Some(old_k),Some(old_v))=>{
    let slot_size=size_of::<Value>();
    let out_cost=Metric{bytes:add(slot_size,old_v.bytes)?,work:work_add(1,old_v.work)?};
    let bytes=add(held.bytes.saturating_sub(old_storage).saturating_sub(old_k.bytes-slot_size).saturating_sub(old_v.bytes-slot_size),new_storage)?;
    let work=held.work.saturating_sub(old_k.work).saturating_sub(old_v.work);
    (Value::Some(Box::new(v)),out_cost,bytes,work)
   }
   _=>{(Value::None,Metric{bytes:size_of::<Value>(),work:1},add(held.bytes.saturating_sub(old_storage),new_storage)?,held.work)}
  };
  frame.put(dest,out_val,out_cost)?;
  frame.put(updated,Value::Map(entries),Metric{bytes:new_bytes,work:new_work})?;
  frame.machine.cursor.next_op+=1;
  self.live_bytes=add(self.live_bytes-before,frame.bytes)?;
  if frame.bytes>before{return self.memory(0);}
  Ok(())
 }
 fn with_index_moving(&mut self,dest:Reg,source:Reg,index:Reg,value:Reg)->Result<(),Error>{
  self.frames.last_mut().unwrap().materialize([source,index,value])?;
  let inputs=self.input([index,value])?;
  let held=self.frames.last().unwrap().get(source)?;
  self.preflight(inputs,size_of::<Value>()*8)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  let frame=self.frames.last_mut().unwrap();
  let before=frame.bytes;
  let pos=frame.machine.sequence_index(index)?;
  let seq_len=match frame.machine.read_ref(source)?{
   Value::Array(v)|Value::Slice(v)=>v.len(),
   Value::Vector{elements,..}=>elements.len(),
   _=>return Err(Error::InvalidPlan("index update requires an array or slice".into())),
  };
  if pos>=seq_len{return Err(Error::InvalidValue("sequence index out of bounds".into()));}
  let elem=frame.read_value(value)?;
  let new_elem_metric=metric(&elem)?;
  let (old_val,_)=frame.take(source)?;
  let slot_size=size_of::<Value>();
  let (updated,new_bytes,new_work)=match old_val{
   Value::Array(mut values)=>{
    let target=values.get_mut(pos)
     .ok_or_else(||Error::InvalidValue("sequence index out of bounds".into()))?;
    let old_elem=std::mem::replace(target,elem);
    let old_elem_metric=metric(&old_elem)?;
    let new_bytes=add(held.bytes.saturating_sub(old_elem_metric.bytes-slot_size),new_elem_metric.bytes-slot_size)?;
    let new_work=work_add(held.work.saturating_sub(old_elem_metric.work),new_elem_metric.work)?;
    (Value::Array(values),new_bytes,new_work)
   }
   Value::Slice(mut values)=>{
    let target=values.get_mut(pos)
     .ok_or_else(||Error::InvalidValue("sequence index out of bounds".into()))?;
    let old_elem=std::mem::replace(target,elem);
    let old_elem_metric=metric(&old_elem)?;
    let new_bytes=add(held.bytes.saturating_sub(old_elem_metric.bytes-slot_size),new_elem_metric.bytes-slot_size)?;
    let new_work=work_add(held.work.saturating_sub(old_elem_metric.work),new_elem_metric.work)?;
    (Value::Slice(values),new_bytes,new_work)
   }
   Value::Vector{mut elements,capacity}=>{
    let target=elements.get_mut(pos)
     .ok_or_else(||Error::InvalidValue("sequence index out of bounds".into()))?;
    let old_elem=std::mem::replace(target,elem);
    let old_elem_metric=metric(&old_elem)?;
    let new_bytes=add(held.bytes.saturating_sub(old_elem_metric.bytes-slot_size),new_elem_metric.bytes-slot_size)?;
    let new_work=work_add(held.work.saturating_sub(old_elem_metric.work),new_elem_metric.work)?;
    (Value::Vector{elements,capacity},new_bytes,new_work)
   }
   _=>return Err(Error::InvalidPlan("index update requires an array or slice".into())),
  };
  frame.put(dest,updated,Metric{bytes:new_bytes,work:new_work})?;
  frame.machine.cursor.next_op+=1;
  self.live_bytes=add(self.live_bytes-before,frame.bytes)?;
  if frame.bytes>before{return self.memory(0);}
  Ok(())
 }
 // Reserve every independent snapshot before cloning any of them. A register
 // can contribute both a reply and any number of retained bindings.
 fn preflight_exit(&mut self,input:Option<Reg>,returning:bool,block:usize)->Result<(),Error>{
  let retained=if returning&&self.frames.len()==1{
   self.session.map(|session|session.returns.get(&block)
    .ok_or_else(||Error::InvalidPlan("session return has no binding side table".into()))).transpose()?
  }else{None};
  let inputs=self.input(input.into_iter().chain(retained.into_iter().flatten().copied()))?;
  self.preflight(inputs,mul(retained.map_or(0,Vec::len),size_of::<Value>())?)?;
  if let Some(registers)=retained{self.retain(registers)?;}
  Ok(())
 }
 /// Populate the private candidate vector only after its full copy/validation
 /// cost was included in the root return preflight. Reading instead of taking
 /// makes duplicate captures and reply/capture aliases independent snapshots.
 fn retain(&mut self,registers:&[Reg])->Result<(),Error>{
  let session=self.session.ok_or_else(||Error::InvalidPlan("retention without session".into()))?;
  if !self.retained.is_empty()||registers.len()!=session.bindings.len(){
   return Err(Error::InvalidPlan("invalid session binding count".into()));
  }
  let mut values=Vec::new();
  values.try_reserve_exact(registers.len()).map_err(|_|Error::MemoryExceeded)?;
  let mut bytes=mul(values.capacity(),size_of::<Value>())?;
  for (register,shape) in registers.iter().zip(&session.bindings){
   self.control()?;
   let frame=self.frames.last().ok_or_else(||Error::InvalidPlan("session return without frame".into()))?;
   let value=frame.read_value(*register)?;
   shape.validate_value(&value).map_err(|error|Error::InvalidValue(error.0))?;
   bytes=add(bytes,metric(&value)?.bytes-size_of::<Value>())?;
   values.push(value);
  }
  self.control()?;
  self.memory(bytes)?;
  self.retained=values;self.retained_bytes=bytes;
  Ok(())
 }
 fn finish_scalar(&mut self,source:Reg)->Result<bool,Error>{
  let [..,caller,callee]=self.frames.as_slice()else{return Ok(false);};
  let Some(dest)=callee.return_to else{return Ok(false);};
  if callee.scalar_kind(source).is_none()||caller.scalar_kind(dest).is_none(){return Ok(false);}
  // Verified call/return types let the inline word stay in the scalar slots.
  // Invalidate any materialized Value, as in Frame::store.
  let slot=*callee.slot(source)?;
  let mut callee=self.frames.pop().unwrap();
  self.live_bytes-=callee.bytes;
  self.spare=callee.recycle();
  drop(callee);
  let caller=self.frames.last_mut().unwrap();
  caller.slots[caller.prepared.registers.get(dest).0]=slot;
  caller.machine.registers[dest.0]=None;
  self.memory(0)?;
  Ok(true)
 }
 /// Outer Option distinguishes completing the entry from a unit child return.
 fn finish(&mut self,value:Option<Value>)->Result<Option<Option<Value>>,Error>{
  if self.frames.len()==1&&self.session.is_some(){
   let expected=self.frames.last().and_then(|frame|frame.machine.function.signature.result.as_ref());
   match (expected,value.as_ref()){
    (Some(shape),Some(value))=>shape.validate_value(value).map_err(|error|Error::InvalidValue(error.0))?,
    (None,None)=>{},
    _=>return Err(Error::InvalidPlan("session reply kind mismatch".into())),
   }
  }
  let mut frame=self.frames.pop().ok_or_else(||Error::InvalidPlan("missing return frame".into()))?;
  self.live_bytes-=frame.bytes;
  let return_to=frame.return_to;
  if self.frames.is_empty(){return Ok(Some(value));}
  self.spare=frame.recycle();
  drop(frame);
  match (return_to,value){
   (Some(dest),Some(value))=>{
    self.frames.last_mut().unwrap().machine.write(dest,value)?;self.refresh([dest])?;
   }
   (None,None)=>{},
   _=>return Err(Error::InvalidPlan("call/return value mismatch".into())),
  }
  Ok(None)
 }
 fn call(&mut self,target:CallTarget,args:&[Reg],dest:Option<Reg>)->Result<(),Error>{
  if let CallTarget::Function(index)=target{
   return self.invoke(&self.program.functions[index],args,dest);
  }
  self.frames.last_mut().unwrap().materialize(args.iter().copied())?;
  let inputs=self.input(args.iter().copied())?;
  match target{
   CallTarget::Value(_)|CallTarget::Heap(_)|CallTarget::ConstTable(_)|CallTarget::Nif(_)=>{
    let width=if let CallTarget::Value(op)=target{binary_reader_width(op)}else{None};
    let (budget_bytes,budget_work)=width.map_or((inputs.bytes,inputs.work),|width|(width,width as u64));
    let (work,bytes)=value_call_budget(budget_bytes,budget_work)?;
    self.charge(work)?;
    let expanded=if matches!(target,CallTarget::Value(celc_parser::value_builtins::ValueBuiltin::TermDecodeTokens)){
     celc_mir::codecs::expanded_token_scratch(inputs.bytes)
    }else{0};
    self.memory(add(bytes,expanded)?)?;
   }
   CallTarget::Print(_)|CallTarget::Stacktrace|CallTarget::Exc(_)=>self.preflight(inputs,size_of::<Value>()*4)?,
   CallTarget::Function(_)=>unreachable!(),
  }
  self.stats.steps=self.stats.steps.saturating_add(1);
  let machine=&mut self.frames.last_mut().unwrap().machine;
  match target{
   CallTarget::Value(builtin)=>machine.execute_value_builtin(
    &self.program.value_signatures[builtin as usize],args,dest,
    |values|celc_mir::codecs::execute_builtin(builtin,values),
   )?,
   CallTarget::Heap(index)=>machine.heap_builtin(&self.program.heap_operations[index],args,dest)?,
   CallTarget::ConstTable(index)=>{
    let table=&self.program.const_tables[index];
    machine.execute_value_builtin(&table.signature(),args,dest,|values|{
     let [key]=values else{return Err("const table expects 1 key".into());};
     table.lookup_value(key).cloned().ok_or_else(||"non-exhaustive const table lookup".into())
    })?;
   }
   CallTarget::Nif(index)=>{
    let (module,func)=&self.program.nif_targets[index];
    let live=add(add(self.live_bytes,self.retained_bytes)?,self.output.len())?;
    machine.call_nif(module,func,args,dest,self.options.max_memory_bytes.saturating_sub(live))?;
   }
   CallTarget::Print(print)=>{
    self.print(print,args)?;
    self.frames.last_mut().unwrap().machine.cursor.next_op+=1;
    return Ok(());
   }
   CallTarget::Stacktrace=>{
    if let Some(dest)=dest{
     let trace=self.format_current_stacktrace();
     self.frames.last_mut().unwrap().machine.write(dest,Value::Text(trace))?;
    }
    self.frames.last_mut().unwrap().machine.cursor.next_op+=1;
   }
   CallTarget::Exc(exc)=>{
    use celc_mir::atom::AtomId;
    match exc{
     ExcIntrinsic::Class=>{
      let dest=dest.ok_or_else(||Error::InvalidPlan("__cel_exc_class needs dest".into()))?;
      let atom=self.exc_class.unwrap_or_else(||AtomId::from("error"));
      self.frames.last_mut().unwrap().machine.write(dest,Value::Atom(atom))?;
      self.frames.last_mut().unwrap().machine.cursor.next_op+=1;
     }
     ExcIntrinsic::Reason=>{
      let dest=dest.ok_or_else(||Error::InvalidPlan("__cel_exc_reason needs dest".into()))?;
      let atom=self.exc_reason.unwrap_or_else(||AtomId::from("badarg"));
      self.frames.last_mut().unwrap().machine.write(dest,Value::Atom(atom))?;
      self.frames.last_mut().unwrap().machine.cursor.next_op+=1;
     }
     ExcIntrinsic::Trace|ExcIntrinsic::SavedTrace=>{
      let dest=dest.ok_or_else(||Error::InvalidPlan("__cel_exc_trace needs dest".into()))?;
      if matches!(exc,ExcIntrinsic::Trace)&&self.exc_trace.is_empty(){
       self.exc_trace=self.format_current_stacktrace();
      }
      let tr=self.exc_trace.clone();
      self.frames.last_mut().unwrap().machine.write(dest,Value::Text(tr))?;
      self.frames.last_mut().unwrap().machine.cursor.next_op+=1;
     }
     ExcIntrinsic::Raise=>{
      let [cls_r,rsn_r]=args else{return Err(Error::InvalidPlan("__cel_exc_raise expects 2 args".into()));};
      let frame=self.frames.last().unwrap();
      let Value::Atom(cls)=frame.read_value(*cls_r)? else{return Err(Error::InvalidPlan("__cel_exc_raise class must be Atom".into()));};
      let Value::Atom(rsn)=frame.read_value(*rsn_r)? else{return Err(Error::InvalidPlan("__cel_exc_raise reason must be Atom".into()));};
      self.exc_class=Some(cls);
      self.exc_reason=Some(rsn);
      self.exc_trace=self.format_current_stacktrace();
      return Err(Error::Runtime(Fault::Exception{class:cls.as_str().to_owned(),reason:rsn.as_str().to_owned()}));
     }
     ExcIntrinsic::Rethrow=>{
      let cls=self.exc_class.unwrap_or_else(||AtomId::from("error"));
      let rsn=self.exc_reason.unwrap_or_else(||AtomId::from("badarg"));
      return Err(Error::Runtime(Fault::Exception{class:cls.as_str().to_owned(),reason:rsn.as_str().to_owned()}));
     }
     ExcIntrinsic::RethrowSaved=>{
      let [cls_r,rsn_r,tr_r]=args else{return Err(Error::InvalidPlan("__cel_exc_rethrow_saved expects 3 args".into()));};
      let frame=self.frames.last().unwrap();
      let Value::Atom(cls)=frame.read_value(*cls_r)? else{return Err(Error::InvalidPlan("__cel_exc_rethrow_saved class must be Atom".into()));};
      let Value::Atom(rsn)=frame.read_value(*rsn_r)? else{return Err(Error::InvalidPlan("__cel_exc_rethrow_saved reason must be Atom".into()));};
      let Value::Text(tr)=frame.read_value(*tr_r)? else{return Err(Error::InvalidPlan("__cel_exc_rethrow_saved trace must be String".into()));};
      self.exc_class=Some(cls);
      self.exc_reason=Some(rsn);
      self.exc_trace=tr;
      return Err(Error::Runtime(Fault::Exception{class:cls.as_str().to_owned(),reason:rsn.as_str().to_owned()}));
     }
    }
   }
   CallTarget::Function(_)=>unreachable!(),
  }
  self.refresh(dest)
 }
 fn invoke(&mut self,function:&'a PreparedFunction,args:&[Reg],dest:Option<Reg>)->Result<(),Error>{
  self.preflight(self.input(args.iter().copied())?,Frame::storage(&function.function)?)?;
  self.stats.steps=self.stats.steps.saturating_add(1);
  if self.frames.len()>=self.options.max_depth{return Err(Error::DepthExceeded);}
  let caller=self.frames.last().unwrap();
  let mut frame=Frame::with_buffers(function,dest,Arc::clone(&self.program.pin),std::mem::take(&mut self.spare),caller.inline_scalars)?;
  for ((source,target),shape) in args.iter().zip(&function.function.parameters).zip(&function.function.signature.parameters){
   // The verifier already matched the callee signature. Copy inline words
   // directly and keep the existing snapshots for non-scalar arguments.
   if caller.scalar_kind(*source).is_some()&&frame.scalar_kind(*target).is_some(){
    frame.slots[function.registers.get(*target).0] = *caller.slot(*source)?;
   }else{
    frame.store_verified_parameter(*target,shape,caller.read_value(*source)?)?;
   }
  }
  self.frames.last_mut().unwrap().machine.cursor.next_op+=1;
  self.push(frame)
 }
 fn print(&mut self,print:Print,args:&[Reg])->Result<(),Error>{
  let [reg]=args else{return Err(Error::InvalidPlan("print requires one parameter".into()));};
  let value=self.frames.last().unwrap().machine.registers[reg.0].as_ref()
   .ok_or_else(||Error::InvalidPlan("print parameter unavailable".into()))?;
  let bytes=print_bytes(print,value)?;
  let needed=add(self.output.len(),bytes.len())?;
  if needed>self.options.max_output_bytes{return Err(Error::OutputExceeded);}
  self.memory(bytes.len())?;
  self.output.try_reserve_exact(bytes.len()).map_err(|_|Error::MemoryExceeded)?;
  self.output.extend_from_slice(&bytes);Ok(())
 }
 fn growth(&self,op:&Op)->Result<usize,Error>{
  let frame=self.frames.last().unwrap();
  let scalar=|reg:Reg|->Result<usize,Error>{
   match frame.machine.registers.get(reg.0).and_then(Option::as_ref){
    Some(Value::U64(value))=>usize::try_from(*value).map_err(|_|Error::MemoryExceeded),
    Some(Value::I64(value))=>usize::try_from(*value).map_err(|_|Error::InvalidValue("sequence size must be nonnegative".into())),
    _=>Err(Error::InvalidPlan("sequence size requires an integer".into())),
   }
  };
  let bytes=match op{
   Op::VecNew{capacity,..}=>mul(scalar(*capacity)?,size_of::<Value>())?,
   Op::VecReserve{source,additional,..}=>{
    let Some(Value::Vector{elements,capacity})=frame.machine.registers[source.0].as_ref()
     else{return Err(Error::InvalidPlan("reservation requires Vec".into()));};
    let needed=add(elements.len(),scalar(*additional)?)?;
    mul(needed.max(capacity.saturating_mul(2)),size_of::<Value>())?
   }
   _=>mul(nested::defined_register_iter(op).count()+1,size_of::<Value>()*4)?,
  };
  // Allocation growth and argument/frame storage are part of the preflight,
  // even if the operation will later fail its stricter language-level quota.
  Ok(bytes)
 }
}

fn print_bytes(print:Print,value:&Value)->Result<Vec<u8>,Error>{
  Ok(match (print,value){
   (Print::Text,Value::Text(value))=>value.as_bytes().to_vec(),
   (Print::I64,Value::I64(value))=>value.to_string().into_bytes(),
   (Print::U64,Value::U64(value))=>value.to_string().into_bytes(),
   (Print::Bool,Value::Bool(value))=>if *value{b"1".to_vec()}else{b"0".to_vec()},
   _=>return Err(Error::InvalidPlan("print parameter type mismatch".into())),
  })
}

#[cfg(test)]
mod vector_tests{
 use super::*;

 fn compile(source:&str)->Program{
  let ast=celc_parser::parse(source).unwrap();
  Program::new(nested::lower(&ast).unwrap()).unwrap()
 }

 fn mir(program:&Program,entry:&str,args:&[Value],options:Options)->Outcome{
  program.run_with_engine(entry,args,options,Engine::Mir)
 }

 fn sequence(count:usize)->Value{
  Value::Vector{elements:(0..count as u64).map(Value::U64).collect(),capacity:count}
 }

 #[test]
 fn cancellation_between_chained_bundles_keeps_completed_prefix(){
  use nested::{BasicBlock,Block};
  let constant=|dest,value|Op::Const{dest:Reg(dest),value:Value::U64(value)};
  let program=Program::new(vec![Function{
   name:"entry".into(),signature:Signature{parameters:vec![],result:Some(ValueShape::U64)},
   parameters:vec![],kinds:vec![ValueShape::U64;4],captures:vec![],recoverable:false,file:None,locations:vec![],const_tables:Vec::new(),borrowed_params:Vec::new(),
   blocks:vec![
    BasicBlock{operations:vec![constant(0,10),constant(1,20)],exit:Some(Exit::Jump(Block(1))),fault_target:None},
    BasicBlock{operations:vec![constant(2,30),constant(3,42)],exit:Some(Exit::Return(Reg(3))),fault_target:None},
   ],
  }]).unwrap();
  let prepared=program.function("entry").unwrap();
  let bundle=prepared.bundles.as_ref().unwrap().get(0,0).unwrap();
  let mut frame=Frame::new(prepared,std::iter::empty(),None,Arc::clone(&program.pin),FrameBuffers::default(),true).unwrap();
  frame.machine.cursor.entered=true;
  let cancel=Arc::new(AtomicBool::new(false));
  let options=Options{cancel:Some(Arc::clone(&cancel)),..Default::default()};
  let mut runner=Runner{program:&program,session:None,allow_native_callees:false,caller_prefix:Vec::new(),options,frames:Vec::new(),
   prepaid:false,checks:CONTROL_INTERVAL,live_bytes:0,retained:Vec::new(),retained_bytes:0,output:Vec::new(),stats:Stats::default(),spare:FrameBuffers::default(),exc_class:None,exc_reason:None,exc_trace:String::new()};
  runner.push(frame).unwrap();
  runner.control().unwrap();
  // Simulate a flag set after dispatch has polled and the bundle has started.
  cancel.store(true,Ordering::Release);
  assert_eq!(runner.execute_bundle(0,0,true),Err(Error::Cancelled));
  let cursor=runner.frames[0].machine.cursor;
  assert_eq!((cursor.block,cursor.entered,cursor.next_op),(1,false,0));
  assert_eq!(runner.stats.fuel_used,bundle.fuel);
  assert_eq!(runner.stats.steps,3);
  assert_eq!(runner.stats.peak_memory_bytes,runner.live_bytes+bundle.scratch);
 }

 #[test]
 fn controlled_bundles_and_prepared_calls_preserve_accounting_and_output(){
  use std::time::Duration;
  let program=compile(r#"
   next(value: u64): u64 -> return value + 1 .
   report(value: u64) -> print("value="), print_u64(value) .
   entry(n: u64, value: u64): u64 ->
    report(value),
    i: u64 = 0,
    while i < n { i += 1 },
    j = std::json::null(),
    if std::json::is_null(j) -> begin return next(value + i) end end,
    return 0
   .
  "#);
  let args=[Value::U64(4),Value::U64(37)];
  // Compare the Tier 0 accounting paths with identical control options.
  let success=mir(&program,"entry",&args,Options::default());
  assert_eq!(success.reply,Some(Value::U64(42)));
  assert_eq!(success.output,b"value=37");
  let overflow=[Value::U64(0),Value::U64(u64::MAX)];
  let failed=mir(&program,"entry",&overflow,Options::default());
  assert_eq!(failed.error,Some(Error::Runtime(Fault::Arithmetic)));
  assert_eq!(failed.output,b"value=18446744073709551615");

  let cases=[Options::default(),
    Options{max_memory_bytes:success.stats.peak_memory_bytes-1,..Default::default()},
    Options{max_memory_bytes:success.stats.peak_memory_bytes,..Default::default()},
    Options{max_output_bytes:7,..Default::default()},Options{max_depth:1,..Default::default()}];
  let flag=Arc::new(AtomicBool::new(false));
  let deadline=Instant::now()+Duration::from_secs(30);
  let controlled=[(Some(Arc::clone(&flag)),None),(None,Some(deadline))];
  for (cancel,deadline) in &controlled{
   for options in cases.clone(){
    let expected=mir(&program,"entry",&args,options.clone());
    assert_eq!(mir(&program,"entry",&args,Options{cancel:cancel.clone(),deadline:*deadline,..options}),expected);
   }
   assert_eq!(mir(&program,"entry",&overflow,Options{cancel:cancel.clone(),deadline:*deadline,..Default::default()}),failed);
  }
  flag.store(true,Ordering::Release);
  for (options,error) in [
   (Options{cancel:Some(flag),..Default::default()},Error::Cancelled),
   (Options{deadline:Some(Instant::now()),..Default::default()},Error::DeadlineExceeded),
  ]{
   let stopped=mir(&program,"entry",&args,options);
   assert_eq!(stopped.error,Some(error));
   assert_eq!(Stats{backend:"",..stopped.stats},Stats::default());
   assert!(stopped.output.is_empty());
  }
 }

 #[test]
 fn comprehension_and_for_scale_in_default_fuel(){
  let program=compile(r#"
   comprehension(input: Vec<u64>): Vec<u64> ->
    return [x * 3 + 1 || x <- input, x % 2 == 0]
   .
   manual(input: Vec<u64>): Vec<u64> ->
    out: Vec<u64> = vec_new(),
    for x in input begin
     if x % 2 == 0 -> begin vec_push(out, x * 3 + 1) end end
    end,
    return out
   .
  "#);
  for name in ["comprehension","manual"]{
   let mut fuel=0;
   for count in [1024,8192]{
    let result=program.run(name,&[sequence(count)],Options::default());
    assert_eq!(result.error,None,"{name} at {count}");
    let Some(Value::Vector{elements,capacity})=result.reply else{panic!("expected Vec")};
    assert_eq!(capacity,count/2);
    assert_eq!(elements,(0..count as u64).step_by(2).map(|x|Value::U64(x*3+1)).collect::<Vec<_>>());
    if fuel!=0{assert!(result.stats.fuel_used<=fuel*9,"{:?}",result.stats);}
    fuel=result.stats.fuel_used;
   }
  }
 }

 #[test]
 fn retained_vector_versions_and_parallel_loop_swaps_remain_independent(){
  let program=compile(r#"
   versions(input: Vec<u64>): u64 ->
    original = input,
    vec_push(input, 9),
    return len(original) * 100 + len(input) * 10 + input[2]
   .
   swap(): u64 ->
    a: Vec<u64> = vec_new(),
    b: Vec<u64> = vec_new(),
    vec_push(a, 1),
    vec_push(b, 2),
    for x in [1, 2, 3] begin
     previous = a,
     a = b,
     b = previous
    end,
    return a[0] * 10 + b[0]
   .
  "#);
  assert_eq!(program.run("versions",&[sequence(2)],Options::default()).reply,Some(Value::U64(239)));
  assert_eq!(program.run("swap",&[],Options::default()).reply,Some(Value::U64(21)));
 }

 #[test]
 fn disjoint_phi_transfers_match_parallel_staging(){
  let program=compile(r#"
   slots(incoming: Vec<u64>, old: Vec<u64>, keep: Vec<u64>, n: u64, counter: u64): u64 ->
    return n + len(incoming) + len(old) + len(keep) + counter
   .
  "#);
  let prepared=program.function("slots").unwrap();
  let [incoming,old,keep,n,counter]=prepared.function.parameters.as_slice() else{panic!("expected five registers")};
  let args=vec![sequence(5),sequence(16),sequence(3),Value::U64(71),Value::U64(29)];
  let mut staged=Frame::new(prepared,args.iter().cloned().map(Ok),None,Arc::clone(&program.pin),FrameBuffers::default(),true).unwrap();
  let mut direct=Frame::new(prepared,args.into_iter().map(Ok),None,Arc::clone(&program.pin),FrameBuffers::default(),true).unwrap();
  let mut edge=PhiEdge{requires_staging:true,assignments:vec![
   Phi{dest:*old,source:*incoming,transfer:Transfer::Move},
   Phi{dest:*keep,source:*keep,transfer:Transfer::Copy},
   Phi{dest:*counter,source:*n,transfer:Transfer::Copy},
  ]};
  staged.transfer_phis(&edge).unwrap();
  edge.requires_staging=false;
  direct.transfer_phis(&edge).unwrap();
  assert_eq!(direct.machine.registers,staged.machine.registers);
  assert_eq!(direct.bytes,staged.bytes);
  assert_eq!(direct.machine.cursor.next_op,staged.machine.cursor.next_op);
  assert_eq!(direct.slots,staged.slots);
 }

 #[test]
 fn vector_growth_accounts_for_owned_elements_and_keeps_reported_capacity(){
  let program=compile(r#"
   capacity(item: String): u64 ->
    out: Vec<String> = vec_with_capacity(16),
    for ignored in [1, 2, 3] begin
     vec_push(out, clone(item))
    end,
    return vec_capacity(out)
   .
   grow(input: Vec<u64>, item: String): Vec<String> ->
    return [clone(item) || ignored <- input]
   .
  "#);
  let item=Value::Text("x".repeat(200));
  assert_eq!(program.run("capacity",std::slice::from_ref(&item),Options::default()).reply,Some(Value::U64(16)));
  let limited=program.run("grow",&[sequence(512),item],
   Options{max_memory_bytes:96*1024,..Default::default()});
  assert_eq!(limited.error,Some(Error::MemoryExceeded));
 }

 #[test]
 fn bundled_loops_match_individual_execution_and_limits(){
  let mut program=compile(r#"
   fold(input: Vec<u64>): u64 ->
    sum: u64 = 0,
    for x in input begin
     if x % 2 == 0 -> begin sum += x * 3 + 1 end end
    end,
    return sum
   .
   index(input: Vec<u64>, i: u64): u64 ->
    return input[i] + 1
   .
  "#);
  let values=[sequence(32)];
  let overflow=[Value::Vector{elements:vec![Value::U64(u64::MAX-1)].into(),capacity:1}];
  let invalid_index=[sequence(1),Value::U64(2)];
  let success=mir(&program,"fold",&values,Options::default());
  assert_eq!(success.reply,Some(Value::U64(736)));
  let cases=[
   ("fold",values.as_slice(),Options::default()),
   ("fold",values.as_slice(),Options{max_memory_bytes:success.stats.peak_memory_bytes-1,..Options::default()}),
   ("fold",overflow.as_slice(),Options::default()),
   ("index",invalid_index.as_slice(),Options::default()),
  ];
  let bundled=cases.iter().map(|(name,args,options)|mir(&program,name,args,options.clone())).collect::<Vec<_>>();
  assert_eq!(bundled[1].error,Some(Error::MemoryExceeded));
  assert!(matches!(bundled[2].error,Some(Error::Runtime(_))));
  assert!(matches!(bundled[3].error,Some(Error::InvalidValue(_))));
  for function in &mut program.functions{
   assert!(function.bundles.take().is_some());
   function.flow=Flow::default();
  }
  for ((name,args,options),expected) in cases.into_iter().zip(bundled){
   assert_eq!(mir(&program,name,args,options),expected,"{name}");
  }
 }

 #[test]
 fn indexed_scalar_loop_keeps_mixed_phi_costs_and_bounds_failures(){
  let mut program=compile(r#"
   find(values: Vec<u64>, start: u64, x: u64): u64 ->
    pos = start,
    while pos > 0 andalso values[pos - 1] > x { pos -= 1 },
    return pos
   .
  "#);
  let function=program.function("find").unwrap();
  assert!(function.vectors.is_some());
  assert!(function.function.blocks.iter().flat_map(|block|&block.operations).any(|op|
   matches!(op,Op::Phi{dest,sources} if sources.iter().any(|(_,src)|src!=dest&&
    function.registers.get(*src)==function.registers.get(*dest)))));
  assert!(function.function.blocks.iter().enumerate().any(|(from,block)|
   matches!(block.exit,Some(Exit::Jump(to)) if function.flow.scalar_phi(to.0,from).is_some())));
  let success_args=[sequence(6),Value::U64(6),Value::U64(2)];
  let bad_args=[sequence(6),Value::U64(7),Value::U64(2)];
  let success=mir(&program,"find",&success_args,Options::default());
  assert_eq!(success.reply,Some(Value::U64(3)));
  let limits=vec![
   Options{max_memory_bytes:success.stats.peak_memory_bytes-1,..Options::default()},
   Options::default(),
  ];
  let measured=limits.iter().map(|options|mir(&program,"find",&success_args,options.clone())).collect::<Vec<_>>();
  let bad=mir(&program,"find",&bad_args,Options::default());
  assert!(matches!(bad.error,Some(Error::InvalidValue(_))));
  let function=&mut program.functions[program.function_ids["find"]];
  function.bundles=None;
  function.flow=Flow::default();
  for (options,expected) in limits.into_iter().zip(measured){
   assert_eq!(mir(&program,"find",&success_args,options),expected);
  }
  assert_eq!(mir(&program,"find",&bad_args,Options::default()),bad);
 }

 #[test]
 fn typed_scalar_registers_match_generic_operations_and_fault_prefixes(){
  let mut program=compile(r#"
   shift(n: i64, choose: bool): i64 ->
    return if choose -> n + 1; _ -> n - 1 end
   .
   mixed(values: Vec<i64>, flags: Vec<bool>, index: u64): i64 ->
    n = values[index],
    offset: i64 = -n * 2,
    choose = flags[0] != not flags[1],
    out: Vec<i64> = vec_new(),
    vec_push(out, offset),
    result = shift(out[0], choose),
    print_i64(result),
    return result
   .
   signed_div(a: i64, b: i64): i64 -> return a / b + 1 .
   signed_rem(a: i64, b: i64): i64 -> return a % b + 1 .
   signed_neg(a: i64): i64 -> return -a + 1 .
   unsigned_add(a: u64): u64 -> return a + 1 .
   unsigned_sub(a: u64, b: u64): u64 -> return a - b + 1 .
   signed_index(values: Vec<i64>, index: i64): i64 -> return values[index] + 1 .
  "#);
  let values=Value::Vector{elements:vec![Value::I64(4),Value::I64(-8)].into(),capacity:2};
  let flags=Value::Vector{elements:vec![Value::Bool(false),Value::Bool(true)].into(),capacity:2};
  let cases=[
   ("mixed",vec![values.clone(),flags,Value::U64(1)]),
   ("signed_div",vec![Value::I64(i64::MIN),Value::I64(-1)]),
   ("signed_div",vec![Value::I64(1),Value::I64(0)]),
   ("signed_rem",vec![Value::I64(i64::MIN),Value::I64(-1)]),
   ("signed_neg",vec![Value::I64(i64::MIN)]),
   ("unsigned_add",vec![Value::U64(u64::MAX)]),
   ("unsigned_sub",vec![Value::U64(0),Value::U64(1)]),
   ("signed_index",vec![values,Value::I64(-1)]),
  ];
  let mut checked=Vec::new();
  for (index,(name,args)) in cases.into_iter().enumerate(){
   assert!(program.function(name).unwrap().bundles.is_some(),"{name}");
   let result=program.run_with_engine(name,&args,Options::default(),Engine::Mir);
   match index{
    0=>{
     assert_eq!(result.error,None);
     assert_eq!(result.reply,Some(Value::I64(15)));
     assert_eq!(result.output,b"15");
    }
    7=>assert_eq!(result.error,Some(Error::InvalidValue("sequence index must be nonnegative".into()))),
    _=>assert_eq!(result.error,Some(Error::Runtime(Fault::Arithmetic))),
   }
   let options=Options::default();
   checked.push((name,args.clone(),options,result));
  }
  for function in &mut program.functions{function.bundles=None;function.flow=Flow::default();}
  for (name,args,options,expected) in checked{
   assert_eq!(program.run_with_engine(name,&args,options,Engine::Mir),expected,"{name}");
  }
 }

 #[test]
 fn binary_reads_charge_constant_fuel_after_loading_the_buffer(){
  let program=compile(r#"
   read(data: Binary, index: i64): u64 ->
    print("before"),
    return len(data) + data[index]
   .
  "#);
  let mut operation_fuel=None;
  for len in [4096,8192,16384,32768]{
   let mut bytes=vec![0;len];
   bytes[len-1]=42;
   let args=[Value::Bytes(bytes.into()),Value::I64((len-1) as i64)];
   let run=|args:&[Value],options|program.run_with_engine("read",args,options,Engine::Mir);
   let success=run(&args,Options::default());
   assert_eq!(success.error,None);
   assert_eq!(success.reply,Some(Value::U64(len as u64+42)));
   assert_eq!(success.output,b"before");
   let cold=program.run("read",&args,Options::default());
   assert_eq!(cold.stats.backend,"cranelift-jit");
   assert_eq!(cold.reply,success.reply);
   assert_eq!(cold.output,success.output);
   // Entry preflight still accounts four fuel units per input byte.
   let work=success.stats.fuel_used-4*len as u64;
   assert_eq!(work,*operation_fuel.get_or_insert(work),"buffer length {len}");
   for (index,diagnostic) in [(-1,"sequence index must be nonnegative"),(len as i64,"binary index out of bounds")]{
    let mut invalid=args.clone();
    invalid[1]=Value::I64(index);
    let failure=run(&invalid,Options::default());
    assert_eq!(failure.error,Some(Error::InvalidValue(diagnostic.into())));
    assert_eq!(failure.output,b"before");
   }
  }
 }

 #[test]
 fn binary_append_preserves_budget_and_validation_boundaries(){
  let program=compile(r#"
   append(data: Binary, byte: i64): Binary ->
    print("before"),
    binary_push(data, byte),
    return data
   .
  "#);
  let function=program.function("append").unwrap();
  let plan=function.vectors.as_ref().unwrap();
  assert!(function.function.blocks.iter().enumerate().any(|(block,body)|
   body.operations.iter().enumerate().any(|(op,value)|
    matches!(value,Op::BinaryPush{..})&&plan.moves_update_source(block,op))));
  let mut args=[Value::Bytes(vec![1,2,3,4,5,6,7,8].into()),Value::I64(255)];
  let run=|args:&[Value],options|program.run_with_engine("append",args,options,Engine::Mir);
  let success=run(&args,Options::default());
  assert_eq!(success.error,None);
  assert_eq!(success.reply,Some(Value::Bytes(vec![1,2,3,4,5,6,7,8,255].into())));
  let exact=Options{max_memory_bytes:success.stats.peak_memory_bytes,..Options::default()};
  assert_eq!(run(&args,exact.clone()),success);
  let low_memory=run(&args,Options{max_memory_bytes:exact.max_memory_bytes-1,..exact});
  assert_eq!(low_memory.error,Some(Error::MemoryExceeded));
  for (byte,diagnostic) in [(-1,"sequence index must be nonnegative"),(256,"binary byte must be in 0..255")]{
   args[1]=Value::I64(byte);
   let invalid=run(&args,Options::default());
   assert_eq!(invalid.error,Some(Error::InvalidValue(diagnostic.into())));
   assert_eq!(invalid.output,b"before");
  }
  args[0]=Value::Bytes(vec![0;celc_mir::sum_layout::MAX_HEAP_BYTES].into());
  args[1]=Value::I64(0);
  let options=Options{max_memory_bytes:256*1024*1024,..Options::default()};
  let grown=run(&args,options);
  assert_eq!(grown.error,None);
  assert_eq!(grown.output,b"before");
  assert!(matches!(grown.reply,Some(Value::Bytes(ref b)) if b.len()==celc_mir::sum_layout::MAX_HEAP_BYTES+1));
 }

 #[test]
 fn binary_concat_preserves_aliases_and_budget_boundaries(){
  let program=compile(r#"
   join(left: Binary, right: Binary): Binary ->
    print("before"),
    return binary_concat(left, right)
   .
   alias(data: Binary): Binary -> return binary_concat(data, data) .
   reuse(left: Binary, right: Binary): u64 ->
    result: Binary = binary_concat(left, right),
    return result[0] + result[3] + left[0] + right[0]
   .
  "#);
  let run=|entry,args:&[Value],options|program.run_with_engine(entry,args,options,Engine::Mir);
  for (name,alias,moved) in [("join",false,true),("alias",true,false),("reuse",false,false)]{
   let function=program.function(name).unwrap();
   let plan=function.vectors.as_ref().unwrap();
   let (block,op,left,right)=function.function.blocks.iter().enumerate().find_map(|(block,body)|
    body.operations.iter().enumerate().find_map(|(op,value)| match value{
     Op::BinaryConcat{left,right,..}=>Some((block,op,left,right)),
     _=>None,
    })).unwrap();
   assert_eq!(left==right,alias,"{name}");
   assert_eq!(plan.moves_update_source(block,op),moved,"{name}");
  }
  let args=[Value::Bytes(vec![1,2,3].into()),Value::Bytes(vec![4,5].into())];
  let success=run("join",&args,Options::default());
  assert_eq!(success.error,None);
  assert_eq!(success.reply,Some(Value::Bytes(vec![1,2,3,4,5].into())));
  assert_eq!(success.output,b"before");
  let alias=run("alias",&args[..1],Options::default());
  assert_eq!(alias.error,None);
  assert_eq!(alias.reply,Some(Value::Bytes(vec![1,2,3,1,2,3].into())));
  let reuse=run("reuse",&args,Options::default());
  assert_eq!(reuse.error,None);
  assert_eq!(reuse.reply,Some(Value::U64(10)));
  let options=Options{max_memory_bytes:success.stats.peak_memory_bytes,..Options::default()};
  assert_eq!(run("join",&args,options.clone()),success);
  let low_memory=run("join",&args,Options{max_memory_bytes:options.max_memory_bytes-1,..options});
  assert_eq!(low_memory.error,Some(Error::MemoryExceeded));

  let half=celc_mir::sum_layout::MAX_HEAP_BYTES/2;
  let large=[Value::Bytes(vec![0;half].into()),Value::Bytes(vec![0;half+1].into())];
  let options=Options{max_memory_bytes:256*1024*1024,..Options::default()};
  let joined=run("join",&large,options);
  assert_eq!(joined.error,None);
  assert_eq!(joined.output,b"before");
  assert!(matches!(joined.reply,Some(Value::Bytes(ref b)) if b.len()==celc_mir::sum_layout::MAX_HEAP_BYTES+1));
 }

 #[test]
 fn scalar_flow_and_float_bundles_preserve_parallel_values_and_budget_boundaries(){
  use celc_mir::sum_layout::FloatValue;
  let mut program=compile(r#"
   swap(a: f64, b: f64, rounds: u64): f64 ->
    x = a,
    y = b,
    i: u64 = 0,
    while i < rounds {
     old = x,
     x = y,
     y = old,
     i += 1
    },
    return x * 10.0 + y
   .
   branch(a: f64, b: f64, n: u64): bool ->
    i: u64 = 0,
    hits: u64 = 0,
    while i < n {
     if i % 2 == 0 -> begin hits += 1 end end,
     i += 1
    },
    return hits == (n + 1) / 2 andalso a == b
   .
   classify(a: f32, b: f32): bool ->
    x = -(a / b),
    return x != x
   .
   negate(a: f64): f64 -> return a * 1.0 * -1.0 .
  "#);
  let f64_value=|n:f64|Value::Float(FloatValue::F64(n.to_bits()));
  let f32_value=|n:f32|Value::Float(FloatValue::F32(n.to_bits()));
  let swap=program.function("swap").unwrap();
  assert!(swap.function.blocks.iter().enumerate().any(|(from,block)|
   matches!(block.exit,Some(Exit::Jump(to)) if swap.flow.scalar_phi(to.0,from).is_some())));
  let branch=program.function("branch").unwrap();
  assert!((0..branch.function.blocks.len()).any(|block|branch.flow.empty_jumps(block).is_some()));
  let cases=[
   ("swap",vec![f64_value(1.25),f64_value(3.5),Value::U64(3)],f64_value(36.25)),
   ("branch",vec![f64_value(-0.0),f64_value(0.0),Value::U64(7)],Value::Bool(true)),
   ("branch",vec![f64_value(f64::NAN),f64_value(f64::NAN),Value::U64(1)],Value::Bool(false)),
   ("classify",vec![f32_value(0.0),f32_value(0.0)],Value::Bool(true)),
   ("negate",vec![f64_value(0.0)],f64_value(-0.0)),
  ];
  let mut checked=Vec::new();
  for (name,args,reply) in cases{
   let result=program.run_with_engine(name,&args,Options::default(),Engine::Mir);
   assert_eq!(result.error,None,"{name}");
   assert_eq!(result.reply,Some(reply),"{name}");
   checked.push((name,args.clone(),Options::default(),result.clone()));
   let options=Options{max_memory_bytes:result.stats.peak_memory_bytes-1,..Options::default()};
   checked.push((name,args.clone(),options.clone(),program.run_with_engine(name,&args,options,Engine::Mir)));
   let options=Options{cancel:Some(Arc::new(AtomicBool::new(false))),..Options::default()};
   checked.push((name,args.clone(),options.clone(),program.run_with_engine(name,&args,options,Engine::Mir)));
  }
  for function in &mut program.functions{function.bundles=None;function.flow=Flow::default();}
  for (name,args,options,expected) in checked{
   let actual=program.run_with_engine(name,&args,options,Engine::Mir);
   assert_eq!(actual,expected,"{name}");
  }
 }
}

#[cfg(test)]
mod session_tests{
 use super::*;
 use celc_parser::Parameter;

 fn plan(source:&str,bindings:&[(&str,&str)])->nested::session::Plan{
  let ast=celc_parser::parse(source).unwrap();
  let bindings=bindings.iter().map(|(name,ty)|Parameter{
   name:(*name).into(),ty:celc_parser::parse_type(ty).unwrap()
  }).collect::<Vec<_>>();
  nested::session::lower(&ast,"entry",&bindings).unwrap()
 }

 #[test]
 fn retained_bindings_and_reply_do_not_share_an_aggregate_layout(){
  let names=(0..64).map(|index|format!("value{index}")).collect::<Vec<_>>();
  let body=names.iter().enumerate().map(|(index,name)|format!("{name}:i64={index},"))
   .collect::<String>();
  let source=format!("entry():i64 -> {body}value0+value63.");
  let bindings=names.iter().map(|name|(name.as_str(),"i64")).collect::<Vec<_>>();
  let program=SessionProgram::new(plan(&source,&bindings)).unwrap();
  let result=program.run(&[],Options::default());
  assert_eq!(result.outcome.error,None);
  assert_eq!(result.outcome.stats.backend,"cranelift-jit");
  assert!(result.outcome.stats.fuel_used>0);
  assert_eq!(result.outcome.reply,Some(Value::I64(63)));
  assert_eq!(result.bindings,(0..64).map(Value::I64).collect::<Vec<_>>());
 }

 #[test]
 fn duplicate_captures_and_reply_aliases_are_independent_snapshots(){
  let mut plan=plan("entry(value:String):String -> other:String=clone(value),value.",
   &[("value","String"),("other","String")]);
  // A valid MIR side table may intentionally capture the same SSA value
  // twice. It must also remain intact when Return takes that register.
  for site in &mut plan.returns{site.values[1]=site.values[0];}
  let program=SessionProgram::new(plan).unwrap();
  let mut result=program.run(&[Value::Text("saved".into())],Options::default());
  assert_eq!(result.outcome.error,None);
  let Value::Text(first)=&mut result.bindings[0] else{panic!("expected text")};
  first.push_str(" changed");
  assert_eq!(result.bindings[1],Value::Text("saved".into()));
  assert_eq!(result.outcome.reply,Some(Value::Text("saved".into())));
 }

 #[test]
 fn a_retained_old_vector_version_survives_append_in_a_session(){
  let mut plan=plan("entry(items:Vec<u64>):Vec<u64> -> vec_push(items,42),items.",&[("items","Vec<u64>")]);
  plan.returns[0].values[0]=plan.functions[0].parameters[0];
  let program=SessionProgram::new(plan).unwrap();
  let original=Value::Vector{elements:vec![Value::U64(1)].into(),capacity:1};
  let result=program.run(std::slice::from_ref(&original),Options::default());
  assert_eq!(result.outcome.error,None);
  assert_eq!(result.bindings,vec![original]);
  assert!(matches!(result.outcome.reply,Some(Value::Vector{elements,..}) if elements==[Value::U64(1),Value::U64(42)]));
 }

 #[test]
 fn compiled_session_calls_a_helper_without_committing_its_snapshots(){
  let program=SessionProgram::new(plan(r#"
   grow(xs:Vec<u64>,n:u64):Vec<u64> ->
    i:u64=0,
    while i<n{ vec_push(xs,i),i+=1 },
    return xs
   .
   entry(xs:Vec<u64>,n:u64):u64 ->
    next:Vec<u64> = grow(xs,n),
    print_u64(len(next)),
    return len(xs)
   .
  "#,&[("xs","Vec<u64>"),("next","Vec<u64>")])).unwrap();
  let xs=Value::Vector{elements:vec![Value::U64(9)].into(),capacity:1};
  let parameters=[xs.clone(),Value::U64(3)];
  let result=program.run(&parameters,Options::default());
  assert_eq!(result.outcome.error,None);
  assert_eq!(result.outcome.stats.backend,"cranelift-jit");
  assert_eq!(result.outcome.stats.max_depth,2);
  assert_eq!(result.outcome.reply,Some(Value::U64(1)));
  assert_eq!(result.outcome.output,b"4");
  assert_eq!(result.bindings[0],xs);
  assert!(matches!(&result.bindings[1],Value::Vector{elements,..} if elements==&[Value::U64(9),Value::U64(0),Value::U64(1),Value::U64(2)]));
  let failure=program.run(&parameters,Options{max_depth:1,..Options::default()});
  assert_eq!(failure.outcome.error,Some(Error::DepthExceeded));
  assert!(failure.bindings.is_empty());
 }

 #[test]
 fn capture_work_and_memory_are_charged_before_publication(){
  let plan=plan("entry(value:String):String -> print(value),value.",&[("value","String")]);
  let ordinary=Program::new(plan.functions.clone()).unwrap();
  let parameters=[Value::Text("x".repeat(1024))];
  let baseline=ordinary.run_resumable("entry",&parameters,Options::default());
  assert_eq!(baseline.error,None);
  let program=SessionProgram::new(plan).unwrap();
  let result=program.run(&parameters,Options{max_memory_bytes:baseline.stats.peak_memory_bytes,..Options::default()});
  assert_eq!(result.outcome.error,Some(Error::MemoryExceeded));
  assert_eq!(result.outcome.output,baseline.output);
  assert_eq!(result.outcome.reply,None);
  assert!(result.bindings.is_empty());
 }

 #[test]
 fn cancelled_and_failed_calls_never_return_candidate_bindings(){
  let program=SessionProgram::new(plan("entry():i64 -> value:i64=7,print_i64(value),assert(false),value.",
   &[("value","i64")])).unwrap();
  let cancelled=program.run(&[],Options{cancel:Some(Arc::new(AtomicBool::new(true))),..Options::default()});
  assert_eq!(cancelled.outcome.error,Some(Error::Cancelled));
  assert!(cancelled.bindings.is_empty());
  let failed=program.run(&[],Options::default());
  assert_eq!(failed.outcome.error,Some(Error::Runtime(Fault::ExplicitTrap)));
  assert_eq!(failed.outcome.stats.backend,"cranelift-jit");
  assert_eq!(failed.outcome.output,b"7");
  assert!(failed.bindings.is_empty());
 }

 #[test]
 fn constructor_rejects_missing_return_side_table(){
  let mut plan=plan("entry():i64 -> value:i64=7,value.",&[("value","i64")]);
  plan.returns.clear();
  assert!(matches!(SessionProgram::new(plan),Err(Error::InvalidPlan(_))));
 }
}

#[cfg(test)]
mod jit_control_tests{
 use super::*;
 #[test]
 fn cranelift_compiles_only_reachable_functions_and_reuses_their_module(){
  let ast=celc_parser::parse("leaf(x:u64):u64 -> return x+1.
   helper(x:u64):u64 -> return leaf(x).
   entry(x:u64):u64 -> return helper(x).
   other(x:u64):u64 -> return x+2.").unwrap();
  let program=Program::new(nested::lower(&ast).unwrap()).unwrap();
  let first=program.cranelift_program("entry").unwrap();
  assert!(first.supports("helper"));
  assert!(!first.supports("leaf"),"pure leaf callees compile standalone entry lazily");
  assert!(!first.supports("other"));
  assert!(std::ptr::eq(first,program.cranelift_program("helper").unwrap()));
  std::thread::scope(|threads|{
   let jobs:Vec<_>=(0..4).map(|_|threads.spawn(||program.cranelift_program("other").unwrap())).collect();
   let other=program.cranelift_program("other").unwrap();
   for job in jobs{assert!(std::ptr::eq(other,job.join().unwrap()));}
   assert!(!std::ptr::eq(first,other));
  });
 }

 #[test]
 fn jit_binary_phi_selects_correct_length_for_different_length_branches(){
  let source="pick_len(flag: bool, a: Binary, b: Binary): u64 ->
   chosen: Binary = case flag of true -> b; false -> a end,
   return len(chosen)
  .
  entry(flag: bool): u64 ->
   a: Binary = <<1>>,
   b: Binary = <<2, 3>>,
   return pick_len(flag, a, b)
  .";
  let ast=celc_parser::parse(source).unwrap();
  let program=Program::new(nested::lower(&ast).unwrap()).unwrap();
  let r_false=program.run("entry",&[Value::Bool(false)],Options::default());
  assert_eq!(r_false.error,None,"{r_false:?}");
  assert_eq!(r_false.reply,Some(Value::U64(1)));
  let r_true=program.run("entry",&[Value::Bool(true)],Options::default());
  assert_eq!(r_true.error,None,"{r_true:?}");
  assert_eq!(r_true.reply,Some(Value::U64(2)));
 }
 #[test]
 fn jit_packed_short_binary_u16_le_coalescing_compiles_and_evaluates(){
  let source="read_u16_le(b: Binary): u64 ->
   return case len(b) < 2 of
    true -> 0;
    false -> b[0] bor (b[1] bsl 8)
   end
  .
  entry(): u64 ->
   b: Binary = <<1, 2>>,
   return read_u16_le(b)
  .";
  let ast=celc_parser::parse(source).unwrap();
  let program=Program::new(nested::lower(&ast).unwrap()).unwrap();
  let res=program.run("entry",&[],Options::default());
  assert_eq!(res.error,None,"{res:?}");
  assert_eq!(res.reply,Some(Value::U64(513)));
 }
}
