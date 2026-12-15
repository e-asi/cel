//! Version-pinned, canonical continuation checkpoints for both MIR
//! and the native stackless recursive Actor ABI.
//!
//! These are *integrity protected*, not AUTHENTICATED. The caller must
//! obtain the checkpoint from a trusted source and resolve the exact
//! signed CodeImage before restoration. A digest alone does not authorize
//! execution, permit cross-version frame migration, or attest an unsafe
//! native function pointer.
use std::collections::HashMap;
use std::sync::Arc;
use sha2::{Digest,Sha256};
use cel_code_lifetime::CodeImage;
use celc_mir::nested::{self,Function,Op,Signature};
use celc_mir::sum_layout::Value;
use crate::{Cursor,Fault,Machine};
use crate::native::{self as nested_resume_llvm,FRAME_MAGIC,FRAME_HEADER_SIZE,NativeFrame,NativeEntrypoint,NativeTask};

const MIR_MAGIC:&[u8;8]=b"CELMC001";
const MIR_OWNED_MAGIC:&[u8;8]=b"CELMC002";
const NATIVE_MAGIC:&[u8;8]=b"CELNC001";
const ENVELOPE_HEADER:usize=8+4+32;

fn invalid(message:impl Into<String>)->Fault{
 Fault::InvalidPlan(message.into())
}
/// Fixed-format, bounded integrity wrapper with a domain-separated
/// SHA-256 checksum. No trust comes from the embedded checksum itself.
pub(crate) fn seal(magic:&[u8;8],body:&[u8])->Result<Vec<u8>,Fault>{
 let length=u32::try_from(body.len()).map_err(|_|
  invalid("checkpoint payload length overflow")
 )?;
 let len=length.to_le_bytes();
 let mut digest=Sha256::new();
 digest.update(b"cel/continuation/checkpoint/v1\0");
 digest.update(magic);
 digest.update(len);
 digest.update(body);
 let digest:[u8;32]=digest.finalize().into();
 let mut result=Vec::with_capacity(ENVELOPE_HEADER+body.len());
 result.extend_from_slice(magic);
 result.extend_from_slice(&len);
 result.extend_from_slice(&digest);
 result.extend_from_slice(body);
 Ok(result)
}
pub(crate) fn open<'a>(magic:&[u8;8],packet:&'a [u8])->Result<&'a [u8],Fault>{
 if packet.len()<ENVELOPE_HEADER||
    packet.get(..8)!=Some(magic.as_slice()){
  return Err(invalid("unknown or oversized continuation checkpoint"));
 }
 let length=u32::from_le_bytes(packet[8..12].try_into().map_err(|_|
  invalid("invalid checkpoint size prefix")
 )?) as usize;
 if length!=packet.len()-ENVELOPE_HEADER{
  return Err(invalid("continuation checkpoint length mismatch"));
 }
 let mut digest=Sha256::new();
 digest.update(b"cel/continuation/checkpoint/v1\0");
 digest.update(magic);
 digest.update(&packet[8..12]);
 digest.update(&packet[ENVELOPE_HEADER..]);
 if digest.finalize().as_slice()!=&packet[12..ENVELOPE_HEADER]{
  return Err(invalid("continuation checkpoint checksum mismatch"));
 }
 Ok(&packet[ENVELOPE_HEADER..])
}
pub(crate) struct Reader<'a>{bytes:&'a [u8],offset:usize}
impl<'a> Reader<'a>{
 pub(crate) fn new(bytes:&'a [u8])->Self{Self{bytes,offset:0}}
 pub(crate) fn take(&mut self,length:usize)->Result<&'a [u8],Fault>{
  let end=self.offset.checked_add(length).ok_or_else(||
   invalid("continuation checkpoint offset overflow")
  )?;
  let result=self.bytes.get(self.offset..end)
   .ok_or_else(||invalid("truncated continuation checkpoint"))?;
  self.offset=end;
  Ok(result)
 }
 fn byte(&mut self)->Result<u8,Fault>{Ok(self.take(1)?[0])}
 pub(crate) fn u32(&mut self)->Result<u32,Fault>{
  Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_|
   invalid("truncated u32")
  )?))
 }
 pub(crate) fn u64(&mut self)->Result<u64,Fault>{
  Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_|
   invalid("truncated u64")
  )?))
 }
 pub(crate) fn finish(&self)->Result<(),Fault>{
  if self.offset!=self.bytes.len(){
   Err(invalid("trailing bytes in continuation checkpoint"))
  }else{Ok(())}
 }
}
fn append_u32(output:&mut Vec<u8>,n:usize)->Result<(),Fault>{
 let n=u32::try_from(n).map_err(|_|
  invalid("continuation cursor does not fit u32")
 )?;
 output.extend_from_slice(&n.to_le_bytes());
 Ok(())
}
// Message codecs intentionally normalize Vec capacity. An exact paused frame
// also preserves this observable logical property in a bounded sidecar;
// actual Rust buffer capacity and native pointers are never serialized.
/// A checkpoint register file needs the portable format when any register is
/// heap-backed *or* holds an `Owned<T>` carrier: its u64 is a process-local
/// handle that must be frozen, not persisted as a native integer.
fn portable_registers(kinds:&[celc_mir::sum_layout::ValueShape])->bool{
 kinds.iter().any(|shape|shape.contains_heap()||celc_mir::owned_boundary::contains_carrier(shape))
}
fn encode_capacities(value:&Value,bytes:&mut Vec<u8>,depth:usize)->Result<(),Fault>{
 let _ = depth;
 match value{
  Value::Vector{elements,capacity}=>{
   let capacity=u64::try_from(*capacity).map_err(|_|invalid("frame capacity overflow"))?;
   bytes.extend_from_slice(&capacity.to_le_bytes());
   for value in elements{encode_capacities(value,bytes,depth+1)?;}
  }
  Value::Array(values)|Value::Slice(values)|Value::Record(values)=>{
   for value in values{encode_capacities(value,bytes,depth+1)?;}
  }
  Value::Map(entries)=>for (key,value) in entries{
   encode_capacities(key,bytes,depth+1)?;encode_capacities(value,bytes,depth+1)?;
  },
  Value::Some(value)|Value::Ok(value)|Value::Err(value)|Value::Variant{payload:Some(value),..}=>{
   encode_capacities(value,bytes,depth+1)?;
  }
  _=>{},
 }
 Ok(())
}
fn decode_capacities(value:&mut Value,reader:&mut Reader<'_>,depth:usize)->Result<(),Fault>{
 let _ = depth;
 match value{
  Value::Vector{elements,capacity}=>{
   *capacity=usize::try_from(reader.u64()?).map_err(|_|invalid("frame capacity exceeds address space"))?;
   for value in elements{decode_capacities(value,reader,depth+1)?;}
  }
  Value::Array(values)|Value::Slice(values)|Value::Record(values)=>{
   for value in values{decode_capacities(value,reader,depth+1)?;}
  }
  Value::Map(entries)=>for value in entries.values_mut(){
   // Supported Map keys are leaves and do not encode any capacity metadata.
   decode_capacities(value,reader,depth+1)?;
  },
  Value::Some(value)|Value::Ok(value)|Value::Err(value)|Value::Variant{payload:Some(value),..}=>{
   decode_capacities(value,reader,depth+1)?;
  }
  _=>{},
 }
 Ok(())
}
fn fingerprint(function:&Function)->[u8;32]{
 let mut digest=Sha256::new();
 digest.update(b"cel/recursive/mir/frame/v1\0");
 // Intentionally compiler-build-specific: there is NO cross-code-image
 // stable MIR or register layout ABI at this stage.
 digest.update(format!("{function:?}").as_bytes());
 digest.finalize().into()
}
fn verify_code(
 reader:&mut Reader<'_>,code:&CodeImage
)->Result<(),Fault>{
 let version=reader.u64()?;
 let release=reader.take(32)?;
 let schema=reader.u32()?;
 if version!=code.version||
    release!=code.release_id.as_slice()||
    schema!=code.state_schema{
  return Err(invalid("checkpoint belongs to another CodeImage"));
 }
 Ok(())
}
fn encode_code(out:&mut Vec<u8>,code:&CodeImage){
 out.extend_from_slice(&code.version.to_le_bytes());
 out.extend_from_slice(&code.release_id);
 out.extend_from_slice(&code.state_schema.to_le_bytes());
}
fn validate_cursor(function:&Function,cursor:Cursor)->Result<(),Fault>{
 let block=function.blocks.get(cursor.block)
  .ok_or_else(||invalid("checkpoint block outside verified MIR CFG"))?;
 if let Some(predecessor)=cursor.predecessor{
  if predecessor>=function.blocks.len(){
   return Err(invalid("checkpoint Phi predecessor outside CFG"));
  }
 }
 let phi_count=block.operations.iter()
  .take_while(|op|matches!(op,Op::Phi{..})).count();
 if cursor.entered{
  if cursor.next_op<phi_count||cursor.next_op>block.operations.len(){
   return Err(invalid("checkpoint operation cursor outside block"));
  }
 }else if cursor.next_op!=0{
  return Err(invalid("unentered continuation block has nonzero instruction cursor"));
 }
 if phi_count>0{
  let pred=cursor.predecessor.ok_or_else(||
   invalid("Phi block checkpoint has no predecessor")
  )?;
  for op in &block.operations[..phi_count]{
   let Op::Phi{sources,..}=op else{unreachable!()};
   if !sources.iter().any(|(source,_)|source.0==pred){
    return Err(invalid("Phi checkpoint predecessor not on an incoming edge"));
   }
  }
 }
 Ok(())
}
impl Machine{
 /// Save a paused, non-terminal continuation at its exact MIR
 /// instruction boundary. Does not consume or alter the continuation.
 /// Caller must prevent the queued scheduler from racing this snapshot.
 pub fn checkpoint(&self)->Result<Vec<u8>,Fault>{
  if self.terminal{
   return Err(Fault::AlreadyFinished);
  }
  if self.calls.is_some(){
   return Err(invalid("parked helper call-stack serialization is not yet supported"));
  }
  validate_cursor(&self.function,self.cursor)?;
  let owned=portable_registers(&self.function.kinds);
  let mut body=Vec::new();
  encode_code(&mut body,&self.code);
  body.extend_from_slice(&fingerprint(&self.function));
  append_u32(&mut body,self.cursor.block)?;
  append_u32(&mut body,self.cursor.next_op)?;
  append_u32(&mut body,self.cursor.predecessor.unwrap_or(u32::MAX as usize))?;
  body.push(u8::from(self.cursor.entered));
  append_u32(&mut body,self.registers.len())?;
  for (value,kind) in self.registers.iter().zip(&self.function.kinds){
   match value{
    None=>body.push(0),
    Some(value)=>{
     body.push(1);
     if owned{
      let encoded=celc_mir::value_wire::encode(kind,value)
       .map_err(|error|Fault::InvalidValue(error.0))?;
      let mut capacities=Vec::new();encode_capacities(value,&mut capacities,0)?;
      append_u32(&mut body,encoded.len())?;body.extend_from_slice(&encoded);
      append_u32(&mut body,capacities.len())?;body.extend_from_slice(&capacities);
     }else{
      body.extend_from_slice(&kind.encode(value).map_err(|e|Fault::InvalidValue(e.0))?);
     }
    }
   }
  }
  seal(if owned{MIR_OWNED_MAGIC}else{MIR_MAGIC},&body)
 }
 /// Reconstruct the exact MIR program counter and register file.
 /// The supplied CodeImage MUST be the original trusted release;
 /// a newer version is rejected even if its state schema is equal.
 pub fn restore(
  code:Arc<CodeImage>,function:Arc<Function>,
  signatures:&HashMap<String,Signature>,packet:&[u8]
 )->Result<Self,Fault>{
  let owned=portable_registers(&function.kinds);
  // `CELMC001` frames store inline registers, which for a carrier means a
  // bare process-local handle. They cannot be revived: report the format
  // change instead of letting `open` call it a corrupt `CELMC002` packet.
  if owned&&packet.get(..8)==Some(&MIR_MAGIC[..]){
   return Err(invalid(celc_mir::owned_boundary::LEGACY_CARRIER_MESSAGE));
  }
  let mut reader=Reader::new(open(if owned{MIR_OWNED_MAGIC}else{MIR_MAGIC},packet)?);
  verify_code(&mut reader,&code)?;
  if reader.take(32)?!=fingerprint(&function){
   return Err(invalid("checkpoint function MIR fingerprint mismatch"));
  }
  let block=reader.u32()? as usize;
  let next_op=reader.u32()? as usize;
  let pred=reader.u32()?;
  let cursor=Cursor{
   block,next_op,entered:match reader.byte()?{
    0=>false,1=>true,_=>return Err(invalid("invalid checkpoint entered bit")),
   },
   predecessor:if pred==u32::MAX{None}else{Some(pred as usize)},
  };
  let count=reader.u32()? as usize;
  if count!=function.kinds.len(){
   return Err(invalid("checkpoint SSA register arity mismatch"));
  }
  let mut registers=Vec::with_capacity(count);
  for kind in &function.kinds{
   registers.push(match reader.byte()?{
    0=>None,
    1=>{
     if owned{
      let length=reader.u32()? as usize;
      let mut value=celc_mir::value_wire::decode(kind,reader.take(length)?)
       .map_err(|error|Fault::InvalidValue(error.0))?;
      let capacity_length=reader.u32()? as usize;
      let mut capacities=Reader::new(reader.take(capacity_length)?);
      decode_capacities(&mut value,&mut capacities,0)?;capacities.finish()?;
      kind.validate_value(&value).map_err(|error|Fault::InvalidValue(error.0))?;
      Some(value)
     }else{
      let len=kind.layout().map_err(|e|invalid(e.0))?.size;
      Some(kind.decode(reader.take(len)?).map_err(|e|Fault::InvalidValue(e.0))?)
     }
    }
    _=>return Err(invalid("invalid SSA register presence bit")),
   });
  }
  reader.finish()?;
  validate_cursor(&function,cursor)?;
  let args=function.parameters.iter().map(|r|
   registers.get(r.0).and_then(|x|x.as_ref()).cloned()
    .ok_or_else(||invalid("missing checkpoint parameter register"))
  ).collect::<Result<Vec<_>,Fault>>()?;
  // Call the normal admission verifier, including max-frame budget,
  // forbidden external calls and exact parameter types.
  let mut restored=Self::new(code,function,signatures,&args)?;
  restored.registers=registers;
  restored.rebudget()?;
  restored.cursor=cursor;
  Ok(restored)
 }
}
impl NativeFrame{
 /// Native frames can checkpoint only at the returned instruction
 /// boundary, while they are exclusively owned by the caller.
 pub fn checkpoint(&self)->Result<Vec<u8>,Fault>{
  if self.terminal{return Err(Fault::AlreadyFinished);}
  if self.bytes.len()!=self.layout.size||
     self.bytes.get(..8)!=Some(FRAME_MAGIC.to_le_bytes().as_slice()){
   return Err(invalid("native checkpoint contains invalid frame header"));
  }
  let status=u32::from_le_bytes(self.bytes[16..20].try_into()
   .map_err(|_|invalid("invalid native frame status"))?);
  if status>1{return Err(invalid("native frame is not paused or ready"));}
  seal(NATIVE_MAGIC,&self.bytes)
 }
 /// Restore *only* the original code image, frame and native MIR.
 /// This does not resolve a native symbol and never migrates the PC
 /// into another CodeImage or function.
 pub fn restore(
  code:Arc<CodeImage>,function:&Function,
  signatures:&HashMap<String,Signature>,packet:&[u8]
 )->Result<Self,Fault>{
  nested::verify(function,signatures).map_err(|e|invalid(e.0))?;
  let body=open(NATIVE_MAGIC,packet)?;
  let emitted=nested_resume_llvm::native_state_machine(function)?;
  let layout=emitted.layout;
  if body.len()!=layout.size||
     body.len()<FRAME_HEADER_SIZE{
   return Err(invalid("native continuation frame length/layout mismatch"));
  }
  if cfg!(target_endian="big"){
   return Err(invalid("native continuation header requires little endian"));
  }
  if body[..8]!=FRAME_MAGIC.to_le_bytes()||
     body[20..24]!=code.state_schema.to_le_bytes()||
     body[24..32]!=code.version.to_le_bytes()||
     body[32..64]!=code.release_id||
     body[64..96]!=layout.fingerprint{
   return Err(invalid("native frame belongs to another code image or function"));
  }
  let pc=u32::from_le_bytes(body[8..12].try_into().map_err(|_|
   invalid("bad native checkpoint PC")
  )?);
  let predecessor=u32::from_le_bytes(body[12..16].try_into().map_err(|_|
   invalid("bad native checkpoint predecessor")
  )?);
  let status=u32::from_le_bytes(body[16..20].try_into().map_err(|_|
   invalid("bad native checkpoint status")
  )?);
  if pc==0||pc as usize>emitted.step_count||status>1||
     (predecessor!=u32::MAX&&predecessor as usize>=function.blocks.len()){
   return Err(invalid("native resume PC/predecessor/status out of range"));
  }
  // Note: register values not yet produced have zeroed slots. They
  // are not decoded until a completed result, when every output must
  // have canonical bytes of its exact ValueShape.
  Ok(Self{
   code,layout,bytes:body.to_vec(),terminal:false,
  })
 }
}
impl NativeTask{
 /// # Safety
 /// A saved native frame must be reattached to an entrypoint from
 /// the ORIGINAL authenticated and pinned CodeImage. The unsafe
 /// caller must verify dynamic-library symbol identity.
 pub unsafe fn restore(
  code:Arc<CodeImage>,function:&Function,
  signatures:&HashMap<String,Signature>,packet:&[u8],
  entry:NativeEntrypoint
 )->Result<Arc<Self>,Fault>{
  let frame=NativeFrame::restore(code,function,signatures,packet)?;
  Ok(unsafe{NativeTask::new(frame,entry)})
 }
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 use celc_mir::nested;
 use celc_mir::sum_layout::Value;
 #[test]
 fn owned_carrier_registers_force_the_portable_frame(){
  let carrier=celc_mir::sum_layout::ValueShape::Struct{
   name:"__cel_owned_test".into(),
   fields:vec![("__cel_heap_bytes".into(),celc_mir::sum_layout::ValueShape::U64)],
  };
  // A carrier has no heap child, so the old `contains_heap()` check would
  // have persisted the raw process-local handle in an inline frame.
  assert!(!carrier.contains_heap());
  assert!(portable_registers(&[celc_mir::sum_layout::ValueShape::U64,carrier]));
  assert!(!portable_registers(&[
   celc_mir::sum_layout::ValueShape::U64,celc_mir::sum_layout::ValueShape::Bool]));
 }
 fn code()->Arc<CodeImage>{
  Arc::new(CodeImage::new(4,[31u8;32],1,()))
 }
 /// A pre-freeze frame used `CELMC001` with inline registers, which persisted
 /// bare cell handles. It must be identified as an obsolete format instead of
 /// looking like a corrupt modern `CELMC002` packet.
 #[test]
 fn legacy_owned_checkpoint_magic_is_identified_and_refused(){
  let (base,sigs)=function();
  let mut owned=(*base).clone();
  owned.kinds.push(celc_mir::sum_layout::ValueShape::Struct{
   name:"__cel_owned_legacy".into(),
   fields:vec![("__cel_heap_bytes".into(),celc_mir::sum_layout::ValueShape::U64)],
  });
  assert!(portable_registers(&owned.kinds));
  let packet=seal(MIR_MAGIC,b"legacy-inline-registers").unwrap();
  let error=match Machine::restore(code(),Arc::new(owned),&sigs,&packet){
   Ok(_)=>panic!("legacy checkpoint was accepted"),
   Err(error)=>error,
  };
  assert!(format!("{error:?}").contains("legacy Owned"),"{error:?}");
 }
 fn function()->(Arc<Function>,HashMap<String,Signature>){
  let source="fn inc(count:u64)->u64{\
   while count<9{count+=1;}return count;}";
  let ast=parse(source).unwrap();
  let captures=HashMap::from([("inc".to_owned(),vec!["count".to_owned()])]);
  let mut functions=nested::lower_with_captures(&ast,&captures).unwrap();
  let f=Arc::new(functions.remove(0));
  let sig=HashMap::from([(f.name.clone(),f.signature.clone())]);
  (f,sig)
 }
 fn finish(machine:&mut Machine)->crate::Poll{
  let mut tries=0;
  loop{
   let r=machine.poll(2);
   if r!=crate::Poll::Yielded{return r;}
   tries+=1;
   assert!(tries<100_000);
  }
 }
 #[test]
 fn mir_checkpoint_replays_no_instructions_and_keeps_phi_loop_state(){
  let (function,sigs)=function();
  let mut original=Machine::new(code(),Arc::clone(&function),&sigs,
   &[Value::U64(2)]).unwrap();
  assert_eq!(original.poll(7),crate::Poll::Yielded);
  let before=original.cursor();
  let packet=original.checkpoint().unwrap();
  let mut restored=Machine::restore(code(),function,&sigs,&packet).unwrap();
  assert_eq!(restored.cursor(),before);
  assert_eq!(original.poll(0),crate::Poll::Yielded);
  assert_eq!(finish(&mut original),finish(&mut restored));
  assert!(original.checkpoint().is_err());
  assert!(restored.checkpoint().is_err());
 }
 #[test]
 fn mir_checkpoint_rejects_corruption_wrong_image_and_wrong_function(){
  let (function,sigs)=function();
  let frame=Machine::new(code(),Arc::clone(&function),&sigs,
   &[Value::U64(0)]).unwrap();
  let packet=frame.checkpoint().unwrap();
  let mut tampered=packet.clone();
  *tampered.last_mut().unwrap()^=0x40;
  assert!(Machine::restore(code(),Arc::clone(&function),&sigs,&tampered).is_err());
  assert!(Machine::restore(
   Arc::new(CodeImage::new(5,[31u8;32],1,())),
   Arc::clone(&function),&sigs,&packet
  ).is_err());
  assert!(Machine::restore(
   Arc::new(CodeImage::new(4,[30u8;32],1,())),
   Arc::clone(&function),&sigs,&packet
  ).is_err());
  let mut other=(*function).clone();
  other.name="other_name".into();
  assert!(Machine::restore(code(),Arc::new(other),&sigs,&packet).is_err());
  assert!(Machine::restore(code(),function,&sigs,&packet[..20]).is_err());
 }
 #[test]
 fn native_checkpoint_is_frame_exact_and_does_not_migrate_abi(){
  let (function,sigs)=function();
  let frame=NativeFrame::new(code(),&function,&sigs,&[Value::U64(3)]).unwrap();
  let packet=frame.checkpoint().unwrap();
  let restored=NativeFrame::restore(code(),&function,&sigs,&packet).unwrap();
  assert_eq!(restored.pc().unwrap(),frame.pc().unwrap());
  assert_eq!(restored.layout(),frame.layout());
  assert_eq!(restored.code_version(),4);
  assert!(restored.frame_size()>0);
  let mut corrupt=packet.clone();
  corrupt[ENVELOPE_HEADER+24]^=1;
  assert!(NativeFrame::restore(code(),&function,&sigs,&corrupt).is_err());
  assert!(NativeFrame::restore(
   Arc::new(CodeImage::new(4,[22u8;32],1,())),
   &function,&sigs,&packet
  ).is_err());
 }
 #[test]
 fn native_checkpoint_restores_yielded_pc_and_rejects_invalid_positions(){
  let (function,sigs)=function();
  let mut frame=NativeFrame::new(code(),&function,&sigs,
   &[Value::U64(5)]).unwrap();
  frame.bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
  frame.bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
  let packet=frame.checkpoint().unwrap();
  let resumed=NativeFrame::restore(code(),&function,&sigs,&packet).unwrap();
  assert_eq!(resumed.pc().unwrap(),2);
  let mut forged=frame;
  forged.bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
  let packet=forged.checkpoint().unwrap();
  assert!(NativeFrame::restore(code(),&function,&sigs,&packet).is_err());
 }
 #[test]
 fn checksum_wrapper_rejects_trailing_data_wrong_magic_and_bad_length(){
  let saved=seal(MIR_MAGIC,b"hello").unwrap();
  assert_eq!(open(MIR_MAGIC,&saved).unwrap(),b"hello");
  assert!(open(NATIVE_MAGIC,&saved).is_err());
  let mut extra=saved.clone();extra.push(0);
  assert!(open(MIR_MAGIC,&extra).is_err());
  let mut wrong=saved;wrong[8]=0xff;
  assert!(open(MIR_MAGIC,&wrong).is_err());
  // Large payloads (> 512 KiB) seal and open cleanly without artificial cap.
  let big=vec![0xABu8;1024*1024];
  let sealed_big=seal(MIR_MAGIC,&big).unwrap();
  assert_eq!(open(MIR_MAGIC,&sealed_big).unwrap(),big.as_slice());
 }
}
