//! Actor-scoped checkpoint ticket. Binds a paused MIR/native frame to
//! its source Actor state snapshot, stable Handler ID and monotonic
//! revision. The ticket itself is checksummed, NOT authenticated.
//!
//! The originating scheduler task is DETACHED and made terminal when
//! the ticket is exported. A restored invocation must pass the same
//! ActorStore revision CAS at publication. This is not a durable
//! exactly-once delivery protocol across process crashes.
use std::sync::Arc;
use cel_code_lifetime::CodeImage;
use cel_schema::{self,Value as WireValue};
use crate::{Fault,Task};
use crate::native::{NativeEntrypoint,NativeTask};
use crate::actor::{
 ActorPlan,ActorStore,ActorInvocation,NativeActorInvocation,
};
use crate::checkpoint::{seal,open,Reader};

const MIR_ACTOR_MAGIC:&[u8;8]=b"CELAC001";
const NATIVE_ACTOR_MAGIC:&[u8;8]=b"CELAN001";
fn bad(message:impl Into<String>)->Fault{
 Fault::InvalidPlan(message.into())
}
struct Ticket{
 handler:u32,revision:u64,original:WireValue,frame:Vec<u8>,
}
fn prepare_original(state:&WireValue)->Result<Vec<u8>,Fault>{
 cel_schema::encode(state)
  .map_err(|e|bad(format!("Actor checkpoint state encode: {e:?}")))
}
fn pack(
 magic:&[u8;8],plan:&celc_actor::nested_contract::ActorTypeContract,
 handler:u32,revision:u64,original:&[u8],frame:&[u8]
)->Result<Vec<u8>,Fault>{
 let mut body=Vec::with_capacity(68+original.len()+frame.len());
 body.extend_from_slice(&plan.actor_type_id.to_le_bytes());
 body.extend_from_slice(&plan.version.to_le_bytes());
 body.extend_from_slice(&plan.directory_hash);
 body.extend_from_slice(&handler.to_le_bytes());
 body.extend_from_slice(&revision.to_le_bytes());
 body.extend_from_slice(&(original.len() as u32).to_le_bytes());
 body.extend_from_slice(original);
 let frame_len=u32::try_from(frame.len()).map_err(|_|
  bad("Actor checkpoint frame too large")
 )?;
 body.extend_from_slice(&frame_len.to_le_bytes());
 body.extend_from_slice(frame);
 seal(magic,&body)
}
fn unpack(
 magic:&[u8;8],plan:&ActorPlan,bytes:&[u8]
)->Result<Ticket,Fault>{
 let mut reader=Reader::new(open(magic,bytes)?);
 let type_id=u128::from_le_bytes(reader.take(16)?.try_into()
  .map_err(|_|bad("Actor checkpoint identity width"))?);
 let version=reader.u32()?;
 let directory=reader.take(32)?;
 if type_id!=plan.contract.actor_type_id||
    version!=plan.contract.version||
    directory!=plan.contract.directory_hash{
  return Err(bad("Actor checkpoint type contract and directory mismatch"));
 }
 let handler=reader.u32()?;
 let revision=reader.u64()?;
 let length=reader.u32()? as usize;
 let original=cel_schema::decode(reader.take(length)?)
  .map_err(|e|bad(format!("Actor checkpoint malformed state: {e:?}")))?;
 let original=plan.contract.validate_state(&original)
  .map_err(|e|bad(e.0))?;
 if !plan.contract.handlers.iter().any(|h|h.id==handler){
  return Err(bad("Actor checkpoint has unknown Handler ID"));
 }
 let frame_len=reader.u32()? as usize;
 let frame=reader.take(frame_len)?.to_vec();
 reader.finish()?;
 Ok(Ticket{handler,revision,original,frame})
}
impl ActorInvocation{
 /// The Task must have acknowledged request_park() and left the
 /// scheduler. Detaching a ticket permanently finishes this task.
 pub fn take_checkpoint(&self)->Result<Vec<u8>,Fault>{
  let original=prepare_original(&self.original)?;
  if !self.task.is_parked(){
   return Err(bad("Actor MIR task must be parked before checkpoint"));
  }
  let frame=self.task.take_parked_checkpoint()?;
  pack(MIR_ACTOR_MAGIC,&self.contract,self.handler_id,
   self.revision,&original,&frame)
 }
}
impl NativeActorInvocation{
 /// Export the original-image native frame and make its old queued
 /// task terminal. Only the trusted loader may reattach an entrypoint.
 pub fn take_checkpoint(&self)->Result<Vec<u8>,Fault>{
  let original=prepare_original(&self.original)?;
  if !self.task.is_parked(){
   return Err(bad("native Actor task must be parked before checkpoint"));
  }
  let frame=self.task.take_parked_checkpoint()?;
  pack(NATIVE_ACTOR_MAGIC,&self.contract,self.handler_id,
   self.revision,&original,&frame)
 }
}
impl ActorPlan{
 /// Recover the same Handler/frame from the original CodeImage.
 pub fn restore_checkpoint(
  &self,code:Arc<CodeImage>,packet:&[u8]
 )->Result<ActorInvocation,Fault>{
  let ticket=unpack(MIR_ACTOR_MAGIC,self,packet)?;
  if code.state_schema!=self.contract.version{
   return Err(bad("CodeImage schema does not match Actor ticket"));
  }
  let function=Arc::clone(self.functions.get(&ticket.handler)
   .ok_or_else(||bad("Actor checkpoint Handler removed"))?);
  let task=Task::restore(code,function,&self.symbols,&ticket.frame)?;
  Ok(ActorInvocation{
   task,contract:Arc::clone(&self.contract),
   handler_id:ticket.handler,revision:ticket.revision,
   original:ticket.original,
  })
 }
 /// Restore only an image-pinned native entrypoint with the same
 /// generated frame layout. Caller must authenticate loaded symbols.
 ///
 /// # Safety
 /// The entrypoint must come from the SAME authenticated CodeImage
 /// whose identity was verified against the checkpoint.
 pub unsafe fn restore_native_checkpoint(
  &self,code:Arc<CodeImage>,packet:&[u8],
  entry:NativeEntrypoint
 )->Result<NativeActorInvocation,Fault>{
  self.require_native_profile()?;
  let ticket=unpack(NATIVE_ACTOR_MAGIC,self,packet)?;
  if code.state_schema!=self.contract.version{
   return Err(bad("CodeImage schema does not match Actor native ticket"));
  }
  let f=self.functions.get(&ticket.handler)
   .ok_or_else(||bad("Actor native checkpoint Handler removed"))?;
  let task=unsafe{
   NativeTask::restore(code,f,&self.symbols,&ticket.frame,entry)?
  };
  Ok(NativeActorInvocation{
   task,contract:Arc::clone(&self.contract),
   handler_id:ticket.handler,revision:ticket.revision,
   original:ticket.original,
  })
 }
}
impl ActorStore{
 /// Restore only a checkpoint whose original state/revision still
 /// matches the current Actor. Any intervening message or upgrade
 /// invalidates a stale continuation before it is enqueued.
 pub fn restore_checkpoint(
  &self,plan:&ActorPlan,code:Arc<CodeImage>,packet:&[u8]
 )->Result<ActorInvocation,Fault>{
  let restored=plan.restore_checkpoint(code,packet)?;
  self.check_contract(&restored.contract)?;
  self.check_code(&restored.code_image())?;
  let (revision,state)=self.snapshot();
  if revision!=restored.revision||state!=restored.original{
   return Err(bad("Actor checkpoint is stale against current state"));
  }
  Ok(restored)
 }
 /// # Safety
 /// The native symbol must belong to the authenticated pinned image.
 pub unsafe fn restore_native_checkpoint(
  &self,plan:&ActorPlan,code:Arc<CodeImage>,
  packet:&[u8],entry:NativeEntrypoint
 )->Result<NativeActorInvocation,Fault>{
  let restored=unsafe{
   plan.restore_native_checkpoint(code,packet,entry)?
  };
  self.check_contract(&restored.contract)?;
  self.check_code(&restored.code_image())?;
  let (revision,state)=self.snapshot();
  if revision!=restored.revision||state!=restored.original{
   return Err(bad("native Actor checkpoint is stale against current state"));
  }
  Ok(restored)
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 use celc_mir::sum_layout::Value;
 fn plan()->ActorPlan{
  let source=r#"
   module app.journal;
   actor Journal{
    state{
     count:u64=0
     last:Option<Result<u64,bool>>=None()
    }
    on Advance(value:u64)->Option<Result<u64,bool>>{
     while state.count<value{
      state.count+=1,
      state.last=Some(Ok(state.count))
     }
     return state.last;
    }
   }
  "#;
  ActorPlan::compile(&parse(source).unwrap(),"Journal",1).unwrap()
 }
 fn code()->Arc<CodeImage>{
  Arc::new(CodeImage::new(1,[33;32],1,()))
 }
 #[test]
 fn actor_checkpoint_detaches_only_parked_task_and_resumes_from_old_pc(){
  let plan=plan();
  let store=ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,4,code()
  ).unwrap();
  let invocation=store.start(&plan,code(),1,&[Value::U64(7)]).unwrap();
  assert!(invocation.take_checkpoint().is_err());
  assert!(invocation.task().request_park());
  assert!(!invocation.run_slice(1));
  assert!(invocation.task().is_parked());
  let packet=invocation.take_checkpoint().unwrap();
  assert!(invocation.is_finished());
  assert!(invocation.take_checkpoint().is_err());
  let restored=store.restore_checkpoint(&plan,code(),&packet).unwrap();
  let mut steps=0;
  while restored.run_slice(2){
   steps+=1;
   assert!(steps<20_000);
  }
  assert!(store.commit(&restored).unwrap().is_some());
  let (revision,new_state)=store.snapshot();
  assert_eq!(revision,5);
  assert_eq!(plan.contract().read_state_field(&new_state,1).unwrap(),
   Value::U64(7));
 }
 #[test]
 fn actor_checkpoint_denies_stale_state_wrong_handler_and_cross_codeimage(){
  let plan=plan();
  let initial=plan.contract().state_initial.clone();
  let store=ActorStore::new_pinned(&plan,&initial,8,code()).unwrap();
  let invocation=store.start(&plan,code(),1,&[Value::U64(10)]).unwrap();
  invocation.task().request_park();
  assert!(!invocation.run_slice(3));
  let packet=invocation.take_checkpoint().unwrap();
  let wrong=Arc::new(CodeImage::new(3,[33;32],1,()));
  assert!(plan.restore_checkpoint(wrong,&packet).is_err());
  let mut changed=packet.clone();
  *changed.last_mut().unwrap()^=1;
  assert!(store.restore_checkpoint(&plan,code(),&changed).is_err());
  assert!(plan.restore_checkpoint(code(),&packet).is_ok());
  let other=store.start(&plan,code(),1,&[Value::U64(3)]).unwrap();
  let mut ticks=0;
  while other.run_slice(8){
   ticks+=1;assert!(ticks<10000);
  }
  store.commit(&other).unwrap();
  assert!(store.restore_checkpoint(&plan,code(),&packet).is_err());
 }
 unsafe extern "C" fn unused_entry(_frame:*mut u8,_fuel:*mut u32)->i32{
  1
 }
 #[test]
 fn actor_native_checkpoint_requires_park_and_matching_frame_identity(){
  let plan=plan();
  let store=ActorStore::new_pinned(
   &plan,&plan.contract().state_initial,15,code()
  ).unwrap();
  // The test stub supplies a valid C signature, not real LLVM code.
  let native=unsafe{
   store.start_native(&plan,code(),1,&[Value::U64(7)],unused_entry)
  }.unwrap();
  assert!(native.take_checkpoint().is_err());
  native.task().request_park();
  assert!(!native.run_slice(1));
  let ticket=native.take_checkpoint().unwrap();
  assert!(native.is_finished());
  let restored=unsafe{
   store.restore_native_checkpoint(&plan,code(),&ticket,unused_entry)
  }.unwrap();
  assert_eq!(restored.task().pc().unwrap(),1);
  assert_eq!(restored.code_image().version,1);
  let mut forged=ticket;
  forged[0]=0;
  assert!(unsafe{
   store.restore_native_checkpoint(&plan,code(),&forged,unused_entry)
  }.is_err());
 }
}
