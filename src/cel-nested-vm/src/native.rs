//! CodeImage-pinned host frame for a compiler-generated *native*
//! recursive SSA stackless entrypoint.
//!
//! The entrypoint receives (ptr frame, ptr u32 fuel), not native
//! aggregate values or pointers into Host Actor state. The frame is a
//! private, ephemeral, same-CodeImage ABI, NEVER a durable checkpoint.
//! This is not a safe FFI sandbox: supplying a foreign or unloaded
//! native function pointer is explicitly UNSAFE for the caller.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool,Ordering};
use std::sync::{Arc,Mutex};
use sha2::{Digest,Sha256};
use cel_code_lifetime::CodeImage;
use cel_scheduler::{Runnable,SchedulerHandle};
use celc_mir::nested::{self,Function,Op,Signature};
use celc_mir::sum_layout::{Value,ValueShape};
use crate::{Completed,Fault};

pub const FRAME_MAGIC:u64=u64::from_le_bytes(*b"CELS0001");
pub const FRAME_HEADER_SIZE:usize=96;
const MAX_NATIVE_STEPS:usize=65_536;
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct Slot{
 pub offset:usize,pub kind:ValueShape,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct FrameLayout{
 pub registers:Vec<Slot>,
 pub output_reply:Option<Slot>,
 pub output_state:Vec<Slot>,
 pub size:usize,
 pub fingerprint:[u8;32],
}
#[derive(Clone,Debug)]
pub struct NativeStateMachine{
 pub entry_symbol:String,
 pub layout:FrameLayout,
 pub entry_pc:u32,
 pub step_count:usize,
}
fn offset_slot(position:&mut usize,kind:&ValueShape)->Result<Slot,Fault>{
 fn named(shape:&ValueShape)->bool{
  match shape{
   ValueShape::Struct{..}|ValueShape::Enum{..}=>true,
   ValueShape::Text|ValueShape::HeapText|ValueShape::Atom|ValueShape::Char|ValueShape::Wide(_)|ValueShape::Float(_)|ValueShape::Vector(_)|ValueShape::Array(_,_)|ValueShape::Slice(_)|ValueShape::Map(_)|ValueShape::Binary=>true,
   ValueShape::Option(value)=>named(value),
   ValueShape::Result(ok,error)=>named(ok)||named(error),
   _=>false,
  }
 }
 if named(kind){return Err(invalid("native Actor continuation does not support struct/enum frames or array/slice/text frames"));}
 let size=kind.layout().map_err(|e|invalid(e.0))?.size;
 let limit=celc_parser::value_limits::max_inline_bytes().map_err(invalid)?;
 if size>limit{return Err(invalid(format!("recursive native inline type exceeds {limit}-byte codegen limit")));}
 let offset=*position;
 *position=position.checked_add(size).ok_or_else(||invalid("stackless frame layout overflow"))?;
 Ok(Slot{offset,kind:kind.clone()})
}
impl FrameLayout{
 pub fn for_function(f:&Function)->Result<Self,Fault>{
  if !f.recoverable{
   return Err(invalid("native resumable profile requires a recoverable Actor function"));
  }
  let mut bytes=FRAME_HEADER_SIZE;
  let mut registers=Vec::new();
  for kind in &f.kinds{registers.push(offset_slot(&mut bytes,kind)?);}
  let output_reply=f.signature.result.as_ref()
   .map(|shape|offset_slot(&mut bytes,shape)).transpose()?;
  let output_state=f.captures.iter()
   .map(|shape|offset_slot(&mut bytes,shape))
   .collect::<Result<Vec<_>,_>>()?;
  let mut hash=Sha256::new();
  hash.update(b"cel.native.stackless.frame.v1\0");
  hash.update(format!("{:?}",f).as_bytes());
  hash.update((bytes as u64).to_le_bytes());
  let fingerprint:[u8;32]=hash.finalize().into();
  Ok(Self{registers,output_reply,output_state,size:bytes,fingerprint})
 }
}
pub fn native_state_machine(f:&Function)->Result<NativeStateMachine,Fault>{
 let layout=FrameLayout::for_function(f)?;
 let mut step_count=0usize;
 for block in &f.blocks{
  step_count+=1+block.operations.iter().filter(|op|!matches!(op,Op::Phi{..})).count()+1;
  if step_count>MAX_NATIVE_STEPS{
   return Err(invalid("native stackless instruction step limit exceeded"));
  }
 }
 Ok(NativeStateMachine{
  entry_symbol:format!("cel_resume_{}",f.name),
  layout,
  entry_pc:1,
  step_count,
 })
}

pub type NativeEntrypoint=unsafe extern "C" fn(*mut u8,*mut u32)->i32;
const STATUS_OFFSET:usize=16;
const PC_OFFSET:usize=8;
const PREDECESSOR_OFFSET:usize=12;
const SCHEMA_OFFSET:usize=20;
const VERSION_OFFSET:usize=24;
const IMAGE_OFFSET:usize=32;
const FINGERPRINT_OFFSET:usize=64;
const COMPLETE_PC:u32=u32::MAX;
const FAILED_PC:u32=u32::MAX-1;
const QUANTUM_LIMIT:u32=16_384;
fn invalid(s:impl Into<String>)->Fault{Fault::InvalidPlan(s.into())}
fn word(bytes:&[u8],offset:usize)->Result<u32,Fault>{
 let data=bytes.get(offset..offset+4).ok_or_else(||
  invalid("native frame u32 out of bounds")
 )?;
 Ok(u32::from_le_bytes(data.try_into().map_err(|_|invalid("u32 width"))?))
}
fn put_u32(bytes:&mut [u8],offset:usize,value:u32){
 bytes[offset..offset+4].copy_from_slice(&value.to_le_bytes());
}
pub struct NativeFrame{
 pub(crate) code:Arc<CodeImage>,
 pub(crate) layout:FrameLayout,
 pub(crate) bytes:Vec<u8>,
 pub(crate) terminal:bool,
}
impl NativeFrame{
 pub fn new(
  code:Arc<CodeImage>,function:&Function,
  signatures:&HashMap<String,Signature>,parameters:&[Value]
 )->Result<Self,Fault>{
  // Frame header PC/status are currently emitted as unaligned native
  // u32 loads, whereas the Host writes canonical LE. Until all header
  // accesses become bytewise, explicitly refuse big-endian hosts.
  if cfg!(target_endian="big"){
   return Err(invalid("native stackless PC/status header requires little-endian Host"));
  }
  nested::verify(function,signatures).map_err(|e|invalid(e.0))?;
  if function.blocks.iter().any(|block|block.operations.iter()
   .any(|op|matches!(op,Op::Call{..}|Op::CallUnit{..}))){
   return Err(invalid("native resumable function cannot call unpinned helpers"));
  }
  if parameters.len()!=function.parameters.len(){
   return Err(Fault::InvalidValue("native frame parameter arity mismatch".into()));
  }
  let layout=FrameLayout::for_function(function)?;
  if layout.size<FRAME_HEADER_SIZE{
   return Err(invalid("native resumable frame header too small"));
  }
  let mut bytes=vec![0u8;layout.size];
  bytes[0..8].copy_from_slice(&FRAME_MAGIC.to_le_bytes());
  put_u32(&mut bytes,PC_OFFSET,1);
  put_u32(&mut bytes,PREDECESSOR_OFFSET,u32::MAX);
  put_u32(&mut bytes,STATUS_OFFSET,0);
  put_u32(&mut bytes,SCHEMA_OFFSET,code.state_schema);
  bytes[VERSION_OFFSET..VERSION_OFFSET+8]
   .copy_from_slice(&code.version.to_le_bytes());
  bytes[IMAGE_OFFSET..IMAGE_OFFSET+32].copy_from_slice(&code.release_id);
  bytes[FINGERPRINT_OFFSET..FINGERPRINT_OFFSET+32]
   .copy_from_slice(&layout.fingerprint);
  for ((reg,value),shape) in function.parameters.iter().zip(parameters)
   .zip(&function.signature.parameters){
   let data=shape.encode(value).map_err(|e|Fault::InvalidValue(e.0))?;
   let slot=layout.registers.get(reg.0)
    .ok_or_else(||invalid("native frame parameter register out of range"))?;
   if slot.kind!=*shape{
    return Err(invalid("native frame parameter signature mismatch"));
   }
   bytes[slot.offset..slot.offset+data.len()].copy_from_slice(&data);
  }
  Ok(Self{code,layout,bytes,terminal:false})
 }
 pub fn code_image(&self)->Arc<CodeImage>{Arc::clone(&self.code)}
 pub fn code_version(&self)->u64{self.code.version}
 pub fn frame_size(&self)->usize{self.layout.size}
 pub fn pc(&self)->Result<u32,Fault>{word(&self.bytes,PC_OFFSET)}
 pub fn is_terminal(&self)->bool{self.terminal}
 pub fn layout(&self)->&FrameLayout{&self.layout}
 fn validate_identity(&self)->Result<(),Fault>{
  let data=&self.bytes;
  if data.len()!=self.layout.size||
     data[0..8]!=FRAME_MAGIC.to_le_bytes()||
     data[SCHEMA_OFFSET..SCHEMA_OFFSET+4]!=self.code.state_schema.to_le_bytes()||
     data[VERSION_OFFSET..VERSION_OFFSET+8]!=self.code.version.to_le_bytes()||
     data[IMAGE_OFFSET..IMAGE_OFFSET+32]!=self.code.release_id||
     data[FINGERPRINT_OFFSET..FINGERPRINT_OFFSET+32]!=self.layout.fingerprint{
   return Err(invalid("native continuation CodeImage/frame identity mismatch"));
  }
  Ok(())
 }
 fn output(&self)->Result<Completed,Fault>{
  let decode=|slot:&Slot|->Result<Value,Fault>{
   let size=slot.kind.layout().map_err(|e|invalid(e.0))?.size;
   let bytes=self.bytes.get(slot.offset..slot.offset+size)
    .ok_or_else(||invalid("native output slot bounds"))?;
   slot.kind.decode(bytes).map_err(|e|Fault::InvalidValue(e.0))
  };
  let reply=self.layout.output_reply.as_ref().map(&decode).transpose()?;
  let state=self.layout.output_state.iter().map(decode)
   .collect::<Result<Vec<_>,Fault>>()?;
  Ok(Completed{reply,state})
 }
 /// The native function must belong to the ORIGINAL CodeImage kept
 /// alive by this frame, must have been generated for this exact
 /// layout/fingerprint, and must not access external effects or other
 /// threads. It cannot be verified from a raw function pointer.
 ///
 /// # Safety
 /// Only pass an entry symbol resolved while owning a pin to the same
 /// CodeImage; caller must enforce its ABI and lifetime. An arbitrary
 /// function pointer may corrupt memory or execute foreign code.
 pub unsafe fn resume_with(
  &mut self,entry:NativeEntrypoint,budget:u32
 )->Result<crate::Poll,Fault>{
  if self.terminal{return Err(Fault::AlreadyFinished);}
  self.validate_identity()?;
  let status=word(&self.bytes,STATUS_OFFSET)?;
  let pc=self.pc()?;
  if status>1||pc==0||pc>=FAILED_PC{
   return Err(invalid("native continuation frame is not resumable"));
  }
  if budget==0{return Ok(crate::Poll::Yielded);}
  let mut fuel=budget.min(QUANTUM_LIMIT);
  // The frame is owned exclusively for this synchronous resume call.
  // On Yield the pointer is no longer used by native code.
  let rc=unsafe{entry(self.bytes.as_mut_ptr(),&mut fuel)};
  self.validate_identity()?;
  let after_status=word(&self.bytes,STATUS_OFFSET)?;
  let after_pc=self.pc()?;
  match rc{
   0 if after_status==2&&after_pc==COMPLETE_PC=>{
    self.terminal=true;
    match self.output(){
     Ok(completed)=>Ok(crate::Poll::Complete(completed)),
     Err(err)=>Ok(crate::Poll::Failed(err)),
    }
   }
   1 if after_status==1&&after_pc>0&&after_pc<FAILED_PC=>
    Ok(crate::Poll::Yielded),
   2 if after_status==3&&after_pc==FAILED_PC=>{
    self.terminal=true;
    Ok(crate::Poll::Failed(Fault::ExplicitTrap))
   }
   _=>{
    self.terminal=true;
    Err(invalid("native resume returned incoherent PC/status/result"))
   }
  }
 }
}
/// Native machine task: one Scheduler consumer, pinning CodeImage
/// throughout all yields. Unsafe construction is required because a
/// raw native symbol cannot prove which CodeImage owns it.
pub struct NativeTask{
 inner:Mutex<NativeFrame>,
 entry:NativeEntrypoint,
 result:Mutex<Option<crate::Poll>>,
 cancelled:AtomicBool,
 finished:AtomicBool,
 admitted:AtomicBool,
 park_requested:AtomicBool,
 parked:AtomicBool,
}
impl NativeTask{
 /// # Safety
 /// The entry pointer must be resolved from the SAME pinned CodeImage
 /// and have the exact generated stackless (frame, fuel) C ABI.
 pub unsafe fn new(
  frame:NativeFrame,entry:NativeEntrypoint
 )->Arc<Self>{
  Arc::new(Self{
   inner:Mutex::new(frame),entry,
   result:Mutex::new(None),cancelled:AtomicBool::new(false),
   finished:AtomicBool::new(false),admitted:AtomicBool::new(false),
   park_requested:AtomicBool::new(false),parked:AtomicBool::new(false),
  })
 }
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
 pub fn cancel(&self){self.cancelled.store(true,Ordering::Release);}
 pub fn is_finished(&self)->bool{self.finished.load(Ordering::Acquire)}
 /// Request scheduler detachment at the next yielded native step.
 pub fn request_park(&self)->bool{
  if self.finished.load(Ordering::Acquire){return false;}
  self.park_requested.store(true,Ordering::Release);true
 }
 pub fn is_parked(&self)->bool{self.parked.load(Ordering::Acquire)}
 /// Export a live CodeImage-pinned frame exactly once. An exported
 /// native frame is never also allowed to resume in the original Task.
 pub fn take_parked_checkpoint(&self)->Result<Vec<u8>,Fault>{
  let mut frame=self.inner.lock().unwrap_or_else(|p|p.into_inner());
  if !self.parked.load(Ordering::Acquire)||
     self.finished.load(Ordering::Acquire){
   return Err(Fault::InvalidPlan(
    "NativeTask is not a parked unfinished continuation".into()
   ));
  }
  let bytes=frame.checkpoint()?;
  frame.terminal=true;
  self.parked.store(false,Ordering::Release);
  self.finished.store(true,Ordering::Release);
  Ok(bytes)
 }
 pub fn take_result(&self)->Option<crate::Poll>{
  self.result.lock().unwrap_or_else(|p|p.into_inner()).take()
 }
 pub fn code_image(&self)->Arc<CodeImage>{
  self.inner.lock().unwrap_or_else(|p|p.into_inner()).code_image()
 }
 pub fn pc(&self)->Result<u32,Fault>{
  self.inner.lock().unwrap_or_else(|p|p.into_inner()).pc()
 }
 pub fn run_slice(&self,budget:usize)->bool{
  <Self as Runnable>::run(self,budget)
 }
}
impl Runnable for NativeTask{
 fn run(&self,budget:usize)->bool{
  if self.finished.load(Ordering::Acquire){return false;}
  let mut frame=self.inner.lock().unwrap_or_else(|p|p.into_inner());
  if self.cancelled.load(Ordering::Acquire){
   *self.result.lock().unwrap_or_else(|p|p.into_inner())=
    Some(crate::Poll::Failed(Fault::Cancelled));
   self.finished.store(true,Ordering::Release);
   return false;
  }
  if self.park_requested.load(Ordering::Acquire){
   self.parked.store(true,Ordering::Release);
   return false;
  }
  // Safety: NativeTask::new is unsafe and pins the image for lifetime.
  let result=unsafe{frame.resume_with(
   self.entry,budget.min(u32::MAX as usize) as u32
  )};
  match result{
   Ok(crate::Poll::Yielded)=>{
    if self.park_requested.load(Ordering::Acquire){
     self.parked.store(true,Ordering::Release);
     false
    }else{true}
   },
   Ok(value)=>{
    *self.result.lock().unwrap_or_else(|p|p.into_inner())=Some(value);
    self.finished.store(true,Ordering::Release);false
   }
   Err(fault)=>{
    *self.result.lock().unwrap_or_else(|p|p.into_inner())=
     Some(crate::Poll::Failed(fault));
    self.finished.store(true,Ordering::Release);false
   }
  }
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 use celc_mir::nested;
 use cel_scheduler::Scheduler;
 use cel_code_lifetime::CodeRegistry;
 fn example()->(Function,HashMap<String,Signature>){
  let ast=parse(
   "fn echo(value:u64)->u64{return value;}"
  ).unwrap();
  let captures=HashMap::from([("echo".into(),vec!["value".into()])]);
  let f=nested::lower_with_captures(&ast,&captures).unwrap().remove(0);
  let sig=HashMap::from([(f.name.clone(),f.signature.clone())]);
  (f,sig)
 }
 fn image()->Arc<CodeImage>{
  Arc::new(CodeImage::new(1,[9;32],1,()))
 }
 // Simulates the native step ABI for host protocol tests only.
 // The actual compiler-generated LLVM step logic is tested separately.
 unsafe extern "C" fn test_entry(frame:*mut u8,fuel:*mut u32)->i32{
  let header=unsafe{std::slice::from_raw_parts_mut(frame,120)};
  let budget=unsafe{&mut *fuel};
  if *budget==0{return 1;}
  *budget-=1;
  let pc=word(header,PC_OFFSET).expect("pc");
  if pc==1{
   put_u32(header,PC_OFFSET,2);
   put_u32(header,STATUS_OFFSET,1);
   1
  }else if pc==2{
   let old=header[96..104].to_vec();
   header[104..112].copy_from_slice(&old);
   header[112..120].copy_from_slice(&old);
   put_u32(header,PC_OFFSET,COMPLETE_PC);
   put_u32(header,STATUS_OFFSET,2);
   0
  }else{3}
 }
 unsafe extern "C" fn invalid_output(frame:*mut u8,_fuel:*mut u32)->i32{
  // The layout for the flag->flag fixture is:
  // header 96 + bool parameter 1 + bool reply 1 + bool capture 1.
  let data=unsafe{std::slice::from_raw_parts_mut(frame,99)};
  data[97]=4; // deliberately non-canonical boolean value
  put_u32(data,PC_OFFSET,COMPLETE_PC);
  put_u32(data,STATUS_OFFSET,2);
  0
 }
 #[test]
 fn host_frame_preserves_code_pin_and_parameter_full_bits(){
  let (func,sigs)=example();
  let frame=NativeFrame::new(image(),&func,&sigs,&[Value::U64(u64::MAX)])
   .unwrap();
  assert_eq!(frame.frame_size(),120);
  assert_eq!(frame.code_version(),1);
  assert_eq!(frame.pc().unwrap(),1);
  assert_eq!(
   u64::from_le_bytes(frame.bytes[96..104].try_into().unwrap()),
   u64::MAX
  );
  assert_eq!(&frame.bytes[32..64],&[9;32]);
  assert_eq!(&frame.bytes[64..96],&frame.layout.fingerprint);
 }
 #[test]
 fn host_frame_yields_and_completes_without_reexecuting_initial_step(){
  let (func,sigs)=example();
  let mut frame=NativeFrame::new(image(),&func,&sigs,
   &[Value::U64(u64::MAX)]).unwrap();
  assert_eq!(unsafe{frame.resume_with(test_entry,0)}.unwrap(),crate::Poll::Yielded);
  assert_eq!(frame.pc().unwrap(),1);
  assert_eq!(unsafe{frame.resume_with(test_entry,1)}.unwrap(),crate::Poll::Yielded);
  assert_eq!(frame.pc().unwrap(),2);
  assert_eq!(unsafe{frame.resume_with(test_entry,1)}.unwrap(),
   crate::Poll::Complete(Completed{
    reply:Some(Value::U64(u64::MAX)),
    state:vec![Value::U64(u64::MAX)],
   }));
  assert_eq!(frame.pc().unwrap(),COMPLETE_PC);
  assert!(matches!(unsafe{frame.resume_with(test_entry,1)},Err(Fault::AlreadyFinished)));
 }
 #[test]
 fn wrong_code_image_identity_fails_before_native_invocation(){
  let (func,sigs)=example();
  let mut frame=NativeFrame::new(image(),&func,&sigs,&[Value::U64(7)]).unwrap();
  frame.bytes[IMAGE_OFFSET]^=1;
  assert!(matches!(
   unsafe{frame.resume_with(test_entry,1)},Err(Fault::InvalidPlan(_))
  ));
  frame.bytes[IMAGE_OFFSET]^=1;
  frame.bytes[FINGERPRINT_OFFSET]^=1;
  assert!(matches!(
   unsafe{frame.resume_with(test_entry,1)},Err(Fault::InvalidPlan(_))
  ));
 }
 #[test]
 fn invalid_native_output_fails_without_exposing_any_completed_state(){
  let ast=parse("fn copy(flag:bool)->bool{return flag;}").unwrap();
  let captures=HashMap::from([("copy".into(),vec!["flag".into()])]);
  let f=nested::lower_with_captures(&ast,&captures).unwrap().remove(0);
  let sig=HashMap::from([(f.name.clone(),f.signature.clone())]);
  let mut frame=NativeFrame::new(image(),&f,&sig,&[Value::Bool(true)]).unwrap();
  assert_eq!(unsafe{frame.resume_with(invalid_output,1)}.unwrap(),
   crate::Poll::Failed(Fault::InvalidValue(
    "invalid bool discriminant".into()
   )));
  assert!(frame.is_terminal());
 }
 #[test]
 fn scheduler_requeues_native_frame_and_owns_original_image_pin(){
  let mut scheduler=Scheduler::new(2,1);
  let registry=CodeRegistry::new(CodeImage::new(1,[9;32],1,()),2).unwrap();
  registry.stage(CodeImage::new(2,[9;32],1,())).unwrap();
  let image=registry.pin(2).unwrap();
  let (func,sigs)=example();
  let frame=NativeFrame::new(image,&func,&sigs,&[Value::U64(8)]).unwrap();
  // Safety: test_entry is a local ABI-compatible stub, not an unloaded DLL.
  let task=unsafe{NativeTask::new(frame,test_entry)};
  assert!(task.enqueue(&scheduler.handle()));
  assert!(!task.enqueue(&scheduler.handle()));
  assert!(!registry.retire_if_unpinned(2));
  let deadline=std::time::Instant::now()+std::time::Duration::from_secs(5);
  while !task.is_finished()&&std::time::Instant::now()<deadline{
   std::thread::sleep(std::time::Duration::from_millis(1));
  }
  assert!(task.is_finished());
  assert_eq!(task.take_result(),Some(crate::Poll::Complete(Completed{
   reply:Some(Value::U64(8)),state:vec![Value::U64(8)]
  })));
  assert_eq!(task.take_result(),None);
  scheduler.shutdown();
  drop(task);
  assert!(registry.retire_if_unpinned(2));
 }
}
