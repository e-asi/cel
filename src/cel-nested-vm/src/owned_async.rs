//! In-process Owned async SSA frames with explicit, one-shot await intents.
//!
//! Frame::new yields explicit intents. Frame::with_program executes declared
//! async bodies with explicit parent frames; only external effects yield an
//! intent. I/O/native callbacks never run here, and print stays in a bounded
//! per-invocation buffer. A send/take is not a remote execution acknowledgement.
//! Poll slices retain the exact MIR cursor; resume never replays earlier code.
//! Cancellation/deadlines are cooperative at instruction boundaries. Bulk Rust
//! primitives are indivisible, with cumulative input-size fuel charged before
//! execution and initial/resumed frame copies. The shared Machine enforces a
//! 64 MiB logical live-value budget.
//! This is neither an OS sandbox, durable checkpoint nor the native frame ABI.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering};
use std::sync::Arc;
use std::time::Instant;
use cel_code_lifetime::CodeImage;
use celc_async_mir::owned::{OwnedPlan,OwnedProgram,SegmentExit,is_print};
use celc_mir::nested;
use celc_mir::sum_layout::{Value,ValueShape};
use crate::{Fault,Machine};
#[path="owned_async_calls.rs"]
mod calls;
#[path="actor_send_loop.rs"]
mod local_send;
#[cfg(test)]
#[path="owned_async_control_tests.rs"]
mod control_tests;

#[derive(Clone,Debug)]
pub struct Options{
 pub deadline:Option<Instant>,pub cancel:Option<Arc<AtomicBool>>,
 pub max_depth:usize,pub max_memory_bytes:usize,
 pub max_output_bytes:usize,
 pub shared:Option<Arc<SharedBudget>>,
 /// Optional invocation-wide output limit for Actors.
 pub shared_output:Option<Arc<OutputBudget>>,
}
#[derive(Debug)]
pub struct OutputBudget{remaining:AtomicUsize,exceeded:AtomicBool}
impl OutputBudget{
 pub fn new(bytes:usize)->Self{Self{remaining:AtomicUsize::new(bytes),exceeded:AtomicBool::new(false)}}
 pub fn exceeded(&self)->bool{self.exceeded.load(Ordering::Acquire)}
 fn charge(&self,bytes:usize)->Result<(),Error>{
  if bytes==0{return Ok(());}
  self.remaining.try_update(Ordering::AcqRel,Ordering::Acquire,|remaining|remaining.checked_sub(bytes))
   .map(|_|()).map_err(|_|{self.exceeded.store(true,Ordering::Release);Error::OutputExceeded})
 }
}
/// Finite request quotas do not restart on child messages or suspension.
/// Only explicitly trusted service control uses rolling external-effect fuel.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum BudgetKind{Finite,Control,Request,Startup}
#[derive(Debug)]
pub struct SharedBudget{output:Arc<AtomicUsize>,kind:BudgetKind,failed:AtomicBool,failure:std::sync::Mutex<Option<Fault>>,participants:std::sync::Mutex<Vec<u64>>}
impl SharedBudget{
 pub fn new(output:usize)->Self{Self{output:Arc::new(AtomicUsize::new(output)),kind:BudgetKind::Finite,failed:AtomicBool::new(false),failure:std::sync::Mutex::new(None),participants:std::sync::Mutex::new(Vec::new())}}
 pub(crate) fn note_actor(&self,id:u64){
  let mut list=crate::lock(&self.participants);
  if list.len()<=32{
   if !list.contains(&id){list.push(id);}
  }else{
   list.push(id);
  }
 }
 pub(crate) fn take_actors(&self)->Vec<u64>{
  let mut list=std::mem::take(&mut *crate::lock(&self.participants));
  if list.len()>1{list.sort_unstable();list.dedup();}
  list
 }
 pub fn service_control(output:usize)->Self{Self{kind:BudgetKind::Control,..Self::new(output)}}
 pub(crate) fn fork_service(&self,control:bool)->Arc<Self>{Arc::new(Self{output:Arc::clone(&self.output),kind:if control{BudgetKind::Control}else{BudgetKind::Request},..Self::new(0)})}
 pub(crate) fn fork_startup(&self)->Arc<Self>{Arc::new(Self{output:Arc::clone(&self.output),kind:BudgetKind::Startup,..Self::new(0)})}
 pub(crate) fn is_control(&self)->bool{self.kind==BudgetKind::Control}
 pub(crate) fn is_request(&self)->bool{self.kind==BudgetKind::Request}
 pub(crate) fn is_startup(&self)->bool{self.kind==BudgetKind::Startup}
 pub(crate) fn is_scoped_work(&self)->bool{matches!(self.kind,BudgetKind::Request|BudgetKind::Startup)}
 pub(crate) fn failed_flag(&self)->&AtomicBool{&self.failed}
 pub fn failure(&self)->Option<Fault>{if self.failed.load(Ordering::Acquire){crate::lock(&self.failure).clone()}else{None}}
 pub(crate) fn fail(&self,fault:Fault){let mut failure=crate::lock(&self.failure);if failure.is_none(){*failure=Some(fault);self.failed.store(true,Ordering::Release);}}
 pub(crate) fn charge_output(&self,bytes:usize)->Result<(),Error>{
  self.output.try_update(Ordering::AcqRel,Ordering::Acquire,|remaining|remaining.checked_sub(bytes))
   .map(|_|()).map_err(|_|{self.fail(Fault::OutputExceeded);Error::OutputExceeded})
 }
}
impl Options{
 /// Fire-and-forget sends detach the caller's cancellation token, but
 /// must inherit every other execution limit, not just the shared ledger.
 pub(crate) fn same_detached_limits(&self,defaults:&Self)->bool{
  self.deadline==defaults.deadline&&
  self.max_depth==defaults.max_depth&&self.max_memory_bytes==defaults.max_memory_bytes&&
  self.max_output_bytes==defaults.max_output_bytes&&
  match (&self.shared,&defaults.shared){
   (None,None)=>true,(Some(a),Some(b))=>Arc::ptr_eq(a,b),_=>false,
  }&&match (&self.shared_output,&defaults.shared_output){
   (None,None)=>true,(Some(a),Some(b))=>Arc::ptr_eq(a,b),_=>false,
  }
 }
 pub(crate) fn charge_output(&self,bytes:usize)->Result<(),Error>{
  if let Some(shared)=&self.shared{shared.charge_output(bytes)?;}
  if let Some(shared)=&self.shared_output{shared.charge(bytes)?;}
  Ok(())
 }
 pub(crate) fn available_output(&self,used:usize)->usize{
  let mut avail=self.max_output_bytes.saturating_sub(used);
  if let Some(shared)=&self.shared{avail=avail.min(shared.output.load(Ordering::Acquire));}
  if let Some(shared)=&self.shared_output{avail=avail.min(shared.remaining.load(Ordering::Acquire));}
  avail
 }
 pub(crate) fn fail_output_exceeded(&self){
  if let Some(shared)=&self.shared{shared.fail(Fault::OutputExceeded);}
  if let Some(shared)=&self.shared_output{shared.exceeded.store(true,Ordering::Release);}
 }
}
impl Default for Options{
 fn default()->Self{Self{deadline:None,cancel:None,max_depth:usize::MAX,max_memory_bytes:usize::MAX,max_output_bytes:usize::MAX,shared:None,shared_output:None}}
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum Error{
 Plan(String),Machine(Fault),Cancelled,DeadlineExceeded,
 AlreadyFinished,NotWaiting,StaleTicket,RequestNotTaken,ReplyType(String),TicketExhausted,
 DepthExceeded,MemoryExceeded,OutputExceeded,
}
impl From<Fault> for Error{fn from(error:Fault)->Self{Self::Machine(error)}}
/// A process-local invocation and await generation. This is a correlation
/// fence, not authentication or a reusable durable request identity.
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct AwaitTicket{pub(crate) invocation:u64,pub(crate) ordinal:u64,pub(crate) version:u64,pub(crate) release:[u8;32]}
impl AwaitTicket{
 pub fn invocation(&self)->u64{self.invocation}
 pub fn ordinal(&self)->u64{self.ordinal}
 pub fn code_version(&self)->u64{self.version}
 pub fn release_id(&self)->[u8;32]{self.release}
}
/// Intentionally not Clone: taking a request transfers its effect intent.
#[derive(Debug,PartialEq,Eq)]
pub struct AwaitRequest{
 pub ticket:AwaitTicket,pub callee:String,pub arguments:Vec<Value>,
 pub result_shape:Option<Arc<ValueShape>>,
}
#[derive(Debug,PartialEq,Eq)]
pub enum Poll{Yielded,Awaiting(AwaitTicket),Complete(Option<Value>),Failed(Error)}
/// Compact inline argument payload for direct local send/request (zero Vec
/// allocation for zero- and one-argument messages).
pub(crate) enum DirectArgs{Empty,One(Value),Many(Vec<Value>)}
impl DirectArgs{
 pub(crate) fn len(&self)->usize{match self{Self::Empty=>0,Self::One(_)=>1,Self::Many(v)=>v.len()}}
 pub(crate) fn as_slice(&self)->&[Value]{match self{Self::Empty=>&[],Self::One(v)=>std::slice::from_ref(v),Self::Many(v)=>v.as_slice()}}
 pub(crate) fn into_vec(self)->Vec<Value>{match self{Self::Empty=>Vec::new(),Self::One(v)=>vec![v],Self::Many(v)=>v}}
 pub(crate) fn from_vec(mut values:Vec<Value>)->Self{
  match values.len(){0=>Self::Empty,1=>Self::One(values.pop().unwrap()),_=>Self::Many(values)}
 }
 fn read_from(machine:&Machine,regs:&[nested::Reg])->Result<Self,Fault>{
  Self::read_with(regs,|reg|machine.read(reg))
 }
 fn read_with(regs:&[nested::Reg],read:impl Fn(nested::Reg)->Result<Value,Fault>)->Result<Self,Fault>{
  Ok(match regs{
   []=>Self::Empty,
   [reg]=>Self::One(read(*reg)?),
   many=>{
    let mut values=Vec::with_capacity(many.len());
    for &reg in many{values.push(read(reg)?);}
    Self::Many(values)
   }
  })
 }
 fn into_request(self,receiver:Value)->Vec<Value>{
  match self{
   Self::Empty=>vec![receiver],
   Self::One(value)=>vec![receiver,value],
   Self::Many(mut values)=>{values.insert(0,receiver);values}
  }
 }
}
/// Zero-allocation inline representation of 1..=4 scalar arguments or a single
/// flat scalar struct (`1..=4` fields) for direct local Actor sends.
///
/// Layout of `meta`:
/// - bits `0..3`: element count (`1..=4`)
/// - bit `3`: `is_record` (`1` = single `Value::Record` argument, `0` = positional scalar args)
/// - bits `4..12`: four 2-bit scalar tags (`0 = U64`, `1 = I64`, `2 = Bool`)
#[derive(Clone,Copy)]
pub(crate) struct InlineScalars{
 pub(crate) meta:u32,
 pub(crate) values:[u64;4],
}
impl InlineScalars{
 pub(crate) const TAG_U64:u32=0;
 pub(crate) const TAG_I64:u32=1;
 pub(crate) const TAG_BOOL:u32=2;
 #[inline]
 fn encode_scalar(value:&Value)->Option<(u32,u64)>{
  match value{
   Value::U64(v)=>Some((Self::TAG_U64,*v)),
   Value::I64(v)=>Some((Self::TAG_I64,*v as u64)),
   Value::Bool(v)=>Some((Self::TAG_BOOL,u64::from(*v))),
   _=>None,
  }
 }
 #[inline]
 pub(crate) fn from_slice(values:&[Value],is_record:bool)->Option<Self>{
  let len=values.len();
  if len==0||len>4{return None;}
  let mut meta=(len as u32)|(u32::from(is_record)<<3);
  let mut packed=[0u64;4];
  for (i,v) in values.iter().enumerate(){
   let (tag,bits)=Self::encode_scalar(v)?;
   meta|=tag<<(4+i*2);
   packed[i]=bits;
  }
  Some(Self{meta,values:packed})
 }
 #[inline]
 pub(crate) fn from_registers<'a>(regs:&[nested::Reg],read:&impl Fn(nested::Reg)->Result<&'a Value,Fault>)->Result<Option<Self>,Fault>{
  match regs{
   []=>Ok(None),
   [reg]=>match read(*reg)?{
    Value::Record(fields)=>Ok(Self::from_slice(fields,true)),
    scalar=>Ok(Self::encode_scalar(scalar).map(|(tag,bits)|Self{
     meta:1|(tag<<4),
     values:[bits,0,0,0],
    })),
   },
   many if many.len()<=4=>{
    let mut meta=many.len() as u32;
    let mut packed=[0u64;4];
    for (i,&reg) in many.iter().enumerate(){
     let Some((tag,bits))=Self::encode_scalar(read(reg)?) else{return Ok(None);};
     meta|=tag<<(4+i*2);
     packed[i]=bits;
    }
    Ok(Some(Self{meta,values:packed}))
   }
   _=>Ok(None),
  }
 }
 #[inline]
 pub(crate) fn len(self)->usize{(self.meta&7) as usize}
 #[inline]
 pub(crate) fn is_record(self)->bool{(self.meta&8)!=0}
 #[inline]
 pub(crate) fn tag_at(self,index:usize)->u32{(self.meta>>(4+index*2))&3}
 #[inline]
 pub(crate) fn single_u64(self)->Option<u64>{(self.meta==1).then_some(self.values[0])}
 #[inline]
 pub(crate) fn value_at(self,index:usize)->Value{
  let bits=self.values[index];
  match self.tag_at(index){
   Self::TAG_U64=>Value::U64(bits),
   Self::TAG_I64=>Value::I64(bits as i64),
   _=>Value::Bool(bits!=0),
  }
 }
 pub(crate) fn into_direct_args(self)->DirectArgs{
  let len=self.len();
  if self.is_record(){
   let mut fields=Vec::with_capacity(len);
   for i in 0..len{fields.push(self.value_at(i));}
   DirectArgs::One(Value::Record(fields))
  }else if len==1{
   DirectArgs::One(self.value_at(0))
  }else{
   let mut values=Vec::with_capacity(len);
   for i in 0..len{values.push(self.value_at(i));}
   DirectArgs::Many(values)
  }
 }
}
pub(crate) enum InlineOpOutcome{
 Done(Option<Value>),
 Suspend,
}
pub(crate) trait ScalarSendRoute {
 fn send(&mut self, value:u64)->Result<(),Fault>;
 fn send_repeat(&mut self, value:u64, count:u32)->Result<u32,Fault>{
  let mut sent=0u32;
  while sent<count{
   self.send(value)?;
   sent+=1;
   if self.congested(){break;}
  }
  Ok(sent)
 }
 fn finish(&mut self)->Result<(),Fault>;
 fn congested(&self)->bool{false}
}
pub(crate) type BoundScalarSend<'a>=Box<dyn ScalarSendRoute+'a>;
pub(crate) trait DirectSendHost{
 fn is_force_exiting(&self)->bool{false}
 fn bind_scalar_send(&self,_callee:&str,_domain:u64,_slot:u64,_options:&Options)->Result<Option<BoundScalarSend<'_>>,Fault>{Ok(None)}
 /// Return None when this host leaves point operations to the external driver.
 fn table_point(&self,_name:&str,_args:&mut [Value],_result:Option<&ValueShape>)->Result<Option<Value>,Fault>{Ok(None)}
 fn code_apply_prepare(&self,_args:&[&Value],_result:Option<&ValueShape>)->crate::scheduled_actor::code::DynamicApplyPlan{crate::scheduled_actor::code::DynamicApplyPlan::LoadNeeded}
 fn monotonic_raw(&self,_op:&str)->Option<u64>{None}
 fn pdict_get_raw(&self,_key:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{None}
 fn pdict_put_raw(&self,_key:&[u8],_val:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{None}
 fn pdict_erase_raw(&self,_key:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{None}
 fn pdict_entries_raw(&self)->Option<Result<Vec<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{None}
 fn pdict_size_raw(&self)->Option<Result<u64,String>>{None}
 fn table_get_raw(&self,_ordered:bool,_id:u64,_key:&[u8])->Option<Result<Option<cel_table::SmallBytes>,String>>{None}
 fn table_put_raw(&self,_ordered:bool,_id:u64,_key:&[u8],_val:&[u8],_if_absent:bool)->Option<Result<bool,String>>{None}
 fn table_remove_raw(&self,_ordered:bool,_id:u64,_key:&[u8])->Option<Result<bool,String>>{None}
 fn table_len_raw(&self,_ordered:bool,_id:u64)->Option<Result<u64,String>>{None}
 #[allow(clippy::type_complexity)]
 fn table_scan_raw(&self,_id:u64,_cursor:u64,_limit:u64)->Option<Result<(u64,Vec<(cel_table::SmallBytes,cel_table::SmallBytes)>),String>>{None}
 fn ordered_table_first_raw(&self,_id:u64)->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{None}
 fn ordered_table_last_raw(&self,_id:u64)->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{None}
 fn ordered_table_prev_raw(&self,_id:u64,_key:&[u8])->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{None}
 fn ordered_table_next_raw(&self,_id:u64,_key:&[u8])->Option<Result<Option<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{None}
 fn ordered_table_range_raw(&self,_id:u64,_start:&[u8],_end:&[u8],_limit:u64)->Option<Result<Vec<(cel_table::SmallBytes,cel_table::SmallBytes)>,String>>{None}
 fn atomic_registry(&self)->Option<&crate::concurrent::Registry>{None}
 fn pdict_cell(&self)->Option<&std::cell::RefCell<Option<Box<crate::process_dict::Dictionary>>>>{None}
 fn table_slot_cell(&self)->Option<&std::cell::RefCell<Option<crate::concurrent::TableSlot>>>{None}
 fn table_registry_owner(&self)->Option<(u64,&crate::concurrent::Registry)>{None}
 fn set_turn_scope(&self,_scope:Option<std::sync::Weak<std::sync::atomic::AtomicBool>>){}
 fn mutex_scope(&self)->Option<std::sync::Weak<std::sync::atomic::AtomicBool>>{None}
 fn send_inline_scalars(&self,_callee:&str,_domain:u64,_slot:u64,_scalars:InlineScalars,_options:&Options)->Result<bool,Fault>{Ok(false)}
 fn send_inline_flat(&self,_callee:&str,_domain:u64,_slot:u64,payload:Box<crate::cranelift_jit::flat_msg::FlatJitPayload>,_options:&Options)->Result<Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>,Fault>{Ok(Some(payload))}
 fn take_recycled_flat(&self,_domain:u64,_slot:u64)->Option<Box<crate::cranelift_jit::flat_msg::FlatJitPayload>>{None}
 fn send_inline(&self,callee:&str,domain:u64,slot:u64,arguments:DirectArgs,options:&Options)->Result<(),Fault>;
 fn request_inline(&self,_callee:&str,_receiver:&Value,_args:&mut DirectArgs,_options:&Options)->Result<InlineOpOutcome,Fault>{
  Ok(InlineOpOutcome::Suspend)
 }
 fn request_inline_one(&self,callee:&str,receiver:&Value,arg:&Value,options:&Options)->Result<InlineOpOutcome,Fault>{
  let mut payload=DirectArgs::One(arg.clone());
  self.request_inline(callee,receiver,&mut payload,options)
 }
 fn receive_inline(&self,_callee:&str,_reference:&Value,_timeout:&Value,_options:&Options)->Result<InlineOpOutcome,Fault>{
  Ok(InlineOpOutcome::Suspend)
 }
 #[allow(clippy::type_complexity)]
 fn packet4_read_inline(&self,_handle:u64,_limit:usize,_max_frames:usize)->Option<Option<(Arc<Vec<u8>>,Vec<(u32,u32)>)>>{None}
 fn packet4_write_inline(&self,_handle:u64,_frames:&[Value])->cel_net::sockets::DirectWrite{cel_net::sockets::DirectWrite::Retry}
 fn call_inline(&self,_callee:&str,_receiver:&Value,_args:&mut DirectArgs,_options:&Options)->Result<InlineOpOutcome,Fault>{
  Ok(InlineOpOutcome::Suspend)
 }
 fn tcp_read_or_arm_inline(&self,_handle:u64,_limit:usize,_ticket:AwaitTicket,_deadline:Option<std::time::Instant>)->Result<TcpReadInlineOutcome,Fault>{Ok(TcpReadInlineOutcome::Fallback)}
 fn tcp_write_or_arm_inline(&self,_handle:u64,_bytes:&celc_mir::sum_layout::SharedBytes,_ticket:AwaitTicket,_deadline:Option<std::time::Instant>)->Result<TcpWriteInlineOutcome,Fault>{Ok(TcpWriteInlineOutcome::Fallback(None))}
 fn tcp_write_slice_or_arm_inline(&self,handle:u64,bytes:&[u8],ticket:AwaitTicket,deadline:Option<std::time::Instant>)->Result<TcpWriteInlineOutcome,Fault>{
  let shared=celc_mir::sum_layout::SharedBytes::from_slice_pooled(bytes);
  self.tcp_write_or_arm_inline(handle,&shared,ticket,deadline)
 }
 fn tcp_close_inline(&self,_handle:u64)->Option<bool>{None}
 fn tcp_set_nodelay_inline(&self,_handle:u64,_enabled:bool)->Option<bool>{None}
 fn tcp_connect_or_arm_inline(&self,_addr:&str,_ticket:AwaitTicket,_frame_deadline:Option<Instant>)->Result<TcpConnectInlineOutcome,Fault>{
  Ok(TcpConnectInlineOutcome::Fallback)
 }
 fn dns_resolve_inline(&self,_host:&str,_port:u64)->Option<Result<String,Fault>>{None}
 fn dns_resolve_inline_buf(&self,_host:&str,_port:u64,_out:&mut [u8;64])->Option<Result<usize,Fault>>{None}
 fn store_get_inline(&self,_handle:u64,_key:&[u8])->Option<Result<Result<Option<celc_mir::sum_layout::SharedBytes>,String>,Fault>>{None}
 fn store_read_inline(&self,_handle:u64,_seq:u64)->Option<Result<Result<Option<celc_mir::sum_layout::SharedBytes>,String>,Fault>>{None}
 fn store_put_inline(&self,_handle:u64,_key:&[u8],_value:&[u8])->Option<Result<Result<bool,String>,Fault>>{None}
 fn store_append_inline(&self,_handle:u64,_value:&[u8])->Option<Result<Result<u64,String>,Fault>>{None}
 fn store_remove_inline(&self,_handle:u64,_key:&[u8])->Option<Result<Result<bool,String>,Fault>>{None}
 fn udp_send_inline(&self,_handle:u64,_ip:&str,_port:u64,_data:&[u8])->Result<UdpSendInlineOutcome,Fault>{
  Ok(UdpSendInlineOutcome::Fallback)
 }
 fn udp_recv_or_arm_inline(&self,_handle:u64,_requested:u64,_ticket:AwaitTicket,_frame_deadline:Option<Instant>)->Result<UdpRecvInlineOutcome,Fault>{
  Ok(UdpRecvInlineOutcome::Fallback)
 }
 fn ws_send_inline(&self,_handle:u64,_opcode:u64,_body:&celc_mir::sum_layout::SharedBytes)->Result<WsSendInlineOutcome,Fault>{
  Ok(WsSendInlineOutcome::Fallback)
 }
 fn ws_recv_or_arm_inline(&self,_handle:u64,_ticket:AwaitTicket,_frame_deadline:Option<Instant>)->Result<WsRecvInlineOutcome,Fault>{
  Ok(WsRecvInlineOutcome::Fallback)
 }
 fn protocol_inline_or_park(&self,_callee:&str,_args:&[Value],_result_shape:Option<&ValueShape>,_ticket:AwaitTicket,_frame_deadline:Option<Instant>)->Result<ProtocolDirectOutcome,Fault>{
  Ok(ProtocolDirectOutcome::Fallback)
 }
 fn proc_sleep_park_inline(&self,_ms:u64,_ticket_fn:&mut dyn FnMut()->Option<AwaitTicket>)->Result<(),Fault>{
  Err(Fault::InvalidValue("sleep_ms driver is not attached".into()))
 }
 fn proc_op_words_inline(
  &self,
  _fast_op:ProcFastOp,
  _callee:&str,
  _arg_words:&[u64],
  _ret_words:&mut [u64],
  _codec:&mut dyn crate::cranelift_jit::proc_stackless::ProcJitWordCodec,
  _ticket_fn:&mut dyn FnMut()->Option<AwaitTicket>,
 )->Result<ProcWordsOutcome,Fault>{
  Ok(ProcWordsOutcome::UseValuePath)
 }
 fn proc_op_inline(
  &self,
  _callee:&str,
  _args:&mut [Value],
  _result_shape:Option<&ValueShape>,
  ticket_fn:&mut dyn FnMut()->Option<AwaitTicket>,
 )->Result<ProcInlineOutcome,Fault>{
  match ticket_fn(){
   Some(ticket)=>Ok(ProcInlineOutcome::Fallback{ticket}),
   None=>Err(Fault::InvalidValue("await ticket exhausted".into())),
  }
 }
 #[inline]
 fn proc_op_inline_fast(
  &self,
  _fast_op:ProcFastOp,
  callee:&str,
  args:&mut [Value],
  result_shape:Option<&ValueShape>,
  ticket_fn:&mut dyn FnMut()->Option<AwaitTicket>,
 )->Result<ProcInlineOutcome,Fault>{
  self.proc_op_inline(callee,args,result_shape,ticket_fn)
 }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
#[repr(u8)]
pub(crate) enum ProcPolymorphicKind{
 Send=0,
 SendAfter=1,
 RecvTryPeek=2,
 RecvTake=3,
 GsCall=4,
 GsCast=5,
 GsStageReply=6,
 GsReplyTo=7,
 GsTakeCall=8,
 GsTakeCast=9,
 GsTakeInfoTerm=10,
 GsTakeInfoTyped=11,
 RecvWaitTake=12,
 RecvWaitTakeOpt=13,
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum ProcFastOp{
 Polymorphic{kind:ProcPolymorphicKind,digest:u64},
 SelfPid,
 SpawnFn,
 SpawnLinkFn,
 SpawnMonitorFn,
 RecvRewind,
 RecvWait,
 RecvSkip,
 RecvDrop,
 GsWaitEvent,
 GsCommitReply,
 GsDiscardFront,
 GsIsParent,
 GsInitAckOk,
 GsInitAckErr,
 GsStart,
 GsStartMonitor,
 GsTakeExit,
 GsTakeDown,
 ExitSignal,
 ExitSelf,
 Hibernate,
 ProcInfo,
 MakeRef,
 RefEq,
 Link,
 Unlink,
 TrapExit,
 Monitor,
 Demonitor,
 Register,
 Unregister,
 Whereis,
 IsAlive,
 CancelTimer,
 ReadTimer,
 TimeoutI64,
 TimeoutAtom,
 TcpListen,
 TcpConnect,
 TcpAccept,
 TcpRead,
 TcpReadExact,
 TcpReadPacket,
 TcpWrite,
 TcpWritePacket,
 TcpClose,
 TcpLocalAddr,
 TcpPeerAddr,
 TcpNodelay,
 TcpSetNodelay,
 TcpSetActive,
 TcpControllingProcess,
 TcpWriteVectored,
 TcpLingerClose,
 TlsListen,
 TlsConnect,
 TlsUpgradeClient,
 TlsHandshake,
 TlsAlpnProtocol,
 DnsResolve,
 H3Listen,
 H3LocalAddr,
 H3PeerAddr,
 H3ControllingProcess,
 H3Close,
 H3Connect,
 H3Accept,
 H3AcceptRequest,
 H3ReadRequest,
 H3Respond,
 H3Request,
 UdpOpen,
 UdpLocalAddr,
 UdpSend,
 UdpRecv,
 UdpClose,
 FsWatchOpen,
 FsWatchSetFilter,
 FsWatchWatch,
 FsWatchUnwatch,
 FsWatchRecv,
 FsWatchBackend,
 FsWatchPlatformInfo,
 FsWatchWatchedCount,
 FsWatchInjectOverflow,
 FsWatchClose,
 Other,
}

impl ProcFastOp{
 pub(crate) fn classify(callee:&str)->Self{
  use celc_actor::proc_lower as pl;
  use celc_parser::proc_syntax as ps;
  let parse_poly=|prefix:&str,kind:ProcPolymorphicKind|->Option<Self>{
   let hex=callee.strip_prefix(prefix)?;
   if hex.len()==16{
    if let Ok(digest)=u64::from_str_radix(hex,16){
     return Some(Self::Polymorphic{kind,digest});
    }
   }
   None
  };
  if callee.starts_with("__cel_proc_"){
   if let Some(op)=parse_poly(pl::GS_CALL_SPEC_PREFIX,ProcPolymorphicKind::GsCall)
    .or_else(||parse_poly(pl::GS_TAKE_CALL_SPEC_PREFIX,ProcPolymorphicKind::GsTakeCall))
    .or_else(||parse_poly(pl::GS_STAGE_REPLY_SPEC_PREFIX,ProcPolymorphicKind::GsStageReply))
    .or_else(||parse_poly(pl::SEND_SPEC_PREFIX,ProcPolymorphicKind::Send))
    .or_else(||parse_poly(pl::RECV_WAIT_TAKE_SPEC_PREFIX,ProcPolymorphicKind::RecvWaitTake))
    .or_else(||parse_poly(pl::RECV_WAIT_TAKE_OPT_SPEC_PREFIX,ProcPolymorphicKind::RecvWaitTakeOpt))
    .or_else(||parse_poly(pl::RECV_TRY_PEEK_SPEC_PREFIX,ProcPolymorphicKind::RecvTryPeek))
    .or_else(||parse_poly(pl::RECV_TAKE_SPEC_PREFIX,ProcPolymorphicKind::RecvTake))
    .or_else(||parse_poly(pl::GS_CAST_SPEC_PREFIX,ProcPolymorphicKind::GsCast))
    .or_else(||parse_poly(pl::GS_TAKE_CAST_SPEC_PREFIX,ProcPolymorphicKind::GsTakeCast))
    .or_else(||parse_poly(pl::GS_REPLY_TO_SPEC_PREFIX,ProcPolymorphicKind::GsReplyTo))
    .or_else(||parse_poly(pl::SEND_AFTER_SPEC_PREFIX,ProcPolymorphicKind::SendAfter))
    .or_else(||parse_poly(pl::GS_TAKE_INFO_TYPED_SPEC_PREFIX,ProcPolymorphicKind::GsTakeInfoTyped))
    .or_else(||parse_poly(pl::GS_TAKE_INFO_TERM_SPEC_PREFIX,ProcPolymorphicKind::GsTakeInfoTerm))
   {
    return op;
   }
  }
  match callee{
   ps::PROC_SELF=>Self::SelfPid,
   ps::PROC_SPAWN_FN=>Self::SpawnFn,
   ps::PROC_SPAWN_LINK_FN=>Self::SpawnLinkFn,
   ps::PROC_SPAWN_MONITOR_FN=>Self::SpawnMonitorFn,
   ps::PROC_RECV_REWIND=>Self::RecvRewind,
   ps::PROC_RECV_WAIT=>Self::RecvWait,
   ps::PROC_RECV_SKIP=>Self::RecvSkip,
   ps::PROC_RECV_DROP=>Self::RecvDrop,
   ps::PROC_GS_WAIT_EVENT=>Self::GsWaitEvent,
   ps::PROC_GS_COMMIT_REPLY=>Self::GsCommitReply,
   ps::PROC_GS_DISCARD_FRONT=>Self::GsDiscardFront,
   ps::PROC_GS_IS_PARENT=>Self::GsIsParent,
   ps::PROC_GS_INIT_ACK_OK=>Self::GsInitAckOk,
   ps::PROC_GS_INIT_ACK_ERR=>Self::GsInitAckErr,
   ps::PROC_GS_START=>Self::GsStart,
   ps::PROC_GS_START_MONITOR=>Self::GsStartMonitor,
   ps::PROC_GS_TAKE_EXIT=>Self::GsTakeExit,
   ps::PROC_GS_TAKE_DOWN=>Self::GsTakeDown,
   ps::PROC_EXIT_SIGNAL=>Self::ExitSignal,
   ps::PROC_EXIT_SELF=>Self::ExitSelf,
   ps::PROC_HIBERNATE=>Self::Hibernate,
   ps::PROC_INFO=>Self::ProcInfo,
   ps::PROC_MAKE_REF|"__cel_local_op_ref_make_ref_0"=>Self::MakeRef,
   "__cel_local_op_ref_ref_eq_0"=>Self::RefEq,
   ps::PROC_LINK=>Self::Link,
   ps::PROC_UNLINK=>Self::Unlink,
   ps::PROC_TRAP_EXIT=>Self::TrapExit,
   ps::PROC_MONITOR=>Self::Monitor,
   ps::PROC_DEMONITOR=>Self::Demonitor,
   ps::PROC_REGISTER=>Self::Register,
   ps::PROC_UNREGISTER=>Self::Unregister,
   ps::PROC_WHEREIS=>Self::Whereis,
   ps::PROC_IS_ALIVE=>Self::IsAlive,
   ps::PROC_CANCEL_TIMER=>Self::CancelTimer,
   ps::PROC_READ_TIMER=>Self::ReadTimer,
   "__cel_proc_timeout_i64"=>Self::TimeoutI64,
   "__cel_proc_timeout_atom"=>Self::TimeoutAtom,
   ps::PROC_TCP_LISTEN=>Self::TcpListen,
   ps::PROC_TCP_CONNECT=>Self::TcpConnect,
   ps::PROC_TCP_ACCEPT=>Self::TcpAccept,
   ps::PROC_TCP_READ=>Self::TcpRead,
   ps::PROC_TCP_READ_EXACT=>Self::TcpReadExact,
   ps::PROC_TCP_READ_PACKET=>Self::TcpReadPacket,
   ps::PROC_TCP_WRITE=>Self::TcpWrite,
   ps::PROC_TCP_WRITE_PACKET=>Self::TcpWritePacket,
   ps::PROC_TCP_CLOSE=>Self::TcpClose,
   ps::PROC_TCP_LOCAL_ADDR=>Self::TcpLocalAddr,
   ps::PROC_TCP_PEER_ADDR=>Self::TcpPeerAddr,
   ps::PROC_TCP_NODELAY=>Self::TcpNodelay,
   ps::PROC_TCP_SET_NODELAY=>Self::TcpSetNodelay,
   ps::PROC_TCP_SET_ACTIVE=>Self::TcpSetActive,
   ps::PROC_TCP_CONTROLLING_PROCESS=>Self::TcpControllingProcess,
   ps::PROC_TCP_WRITE_VECTORED=>Self::TcpWriteVectored,
   ps::PROC_TCP_LINGER_CLOSE=>Self::TcpLingerClose,
   ps::PROC_TLS_LISTEN=>Self::TlsListen,
   ps::PROC_TLS_CONNECT=>Self::TlsConnect,
   ps::PROC_TLS_UPGRADE_CLIENT=>Self::TlsUpgradeClient,
   ps::PROC_TLS_HANDSHAKE=>Self::TlsHandshake,
   ps::PROC_TLS_ALPN_PROTOCOL=>Self::TlsAlpnProtocol,
   ps::PROC_DNS_RESOLVE=>Self::DnsResolve,
   ps::PROC_H3_LISTEN=>Self::H3Listen,
   ps::PROC_H3_LOCAL_ADDR=>Self::H3LocalAddr,
   ps::PROC_H3_PEER_ADDR=>Self::H3PeerAddr,
   ps::PROC_H3_CONTROLLING_PROCESS=>Self::H3ControllingProcess,
   ps::PROC_H3_CLOSE=>Self::H3Close,
   ps::PROC_H3_CONNECT=>Self::H3Connect,
   ps::PROC_H3_ACCEPT=>Self::H3Accept,
   ps::PROC_H3_ACCEPT_REQUEST=>Self::H3AcceptRequest,
   ps::PROC_H3_READ_REQUEST=>Self::H3ReadRequest,
   ps::PROC_H3_RESPOND=>Self::H3Respond,
   ps::PROC_H3_REQUEST=>Self::H3Request,
   ps::PROC_UDP_OPEN=>Self::UdpOpen,
   ps::PROC_UDP_LOCAL_ADDR=>Self::UdpLocalAddr,
   ps::PROC_UDP_SEND=>Self::UdpSend,
   ps::PROC_UDP_RECV=>Self::UdpRecv,
   ps::PROC_UDP_CLOSE=>Self::UdpClose,
   ps::PROC_FS_WATCH_OPEN=>Self::FsWatchOpen,
   ps::PROC_FS_WATCH_SET_FILTER=>Self::FsWatchSetFilter,
   ps::PROC_FS_WATCH_WATCH=>Self::FsWatchWatch,
   ps::PROC_FS_WATCH_UNWATCH=>Self::FsWatchUnwatch,
   ps::PROC_FS_WATCH_RECV=>Self::FsWatchRecv,
   ps::PROC_FS_WATCH_BACKEND=>Self::FsWatchBackend,
   ps::PROC_FS_WATCH_PLATFORM_INFO=>Self::FsWatchPlatformInfo,
   ps::PROC_FS_WATCH_WATCHED_COUNT=>Self::FsWatchWatchedCount,
   ps::PROC_FS_WATCH_INJECT_OVERFLOW=>Self::FsWatchInjectOverflow,
   ps::PROC_FS_WATCH_CLOSE=>Self::FsWatchClose,
   _=>Self::Other,
  }
 }
}

pub(crate) enum ProcWordsOutcome{
 Ready{force_safepoint:bool},
 Parked{ticket:AwaitTicket},
 UseValuePath,
}
pub(crate) enum ProcInlineOutcome{
 Ready(Option<Value>),
 Parked{ticket:AwaitTicket},
 Fallback{ticket:AwaitTicket},
}
pub(crate) enum ProtocolDirectOutcome{
 Ready(Value),
 Parked,
 Fallback,
}
pub(crate) enum WsSendInlineOutcome{
 #[allow(dead_code)]
 Immediate(bool),
 #[allow(dead_code)]
 Err(String),
 Fallback,
}
pub(crate) enum WsRecvInlineOutcome{
 #[allow(dead_code)]
 Immediate{opcode:u8,body:celc_mir::sum_layout::SharedBytes},
 #[allow(dead_code)]
 Armed,
 #[allow(dead_code)]
 Err(String),
 Fallback,
}
pub(crate) enum UdpSendInlineOutcome{
 #[allow(dead_code)]
 Immediate(u64),
 #[allow(dead_code)]
 Err(String),
 Fallback,
}
pub(crate) enum UdpRecvInlineOutcome{
 #[allow(dead_code)]
 Immediate{from_ip:String,from_port:u64,bytes:celc_mir::sum_layout::SharedBytes},
 #[allow(dead_code)]
 Armed,
 #[allow(dead_code)]
 Err(String),
 Fallback,
}
pub(crate) enum TcpReadInlineOutcome{
 Immediate(celc_mir::sum_layout::SharedBytes),
 ImmediateInline{len:u8,buf:[u8;64]},
 Armed,
 Fallback,
}
pub(crate) enum TcpConnectInlineOutcome{
 Immediate(u64),
 Armed,
 Err(String),
 Fallback,
}
pub(crate) enum TcpWriteInlineOutcome{
 Immediate(u64),
 Armed,
 Fallback(Option<cel_net::sockets::PartialWrite>),
}
pub(crate) fn send_from_registers<'a>(host:Option<&dyn DirectSendHost>,name:&str,args:&[nested::Reg],options:&Options,read:impl Fn(nested::Reg)->Result<&'a Value,Fault>)->Result<(),Fault>{
 let host=host.ok_or_else(||Fault::InvalidValue("local Actor driver is not attached".into()))?;
 let Some((&receiver,payload))=args.split_first() else{return Err(Fault::InvalidValue("send needs ActorRef".into()));};
 let Value::Record(receiver)=read(receiver)? else{return Err(Fault::InvalidValue("send needs ActorRef".into()));};
 let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return Err(Fault::InvalidValue("invalid send ActorRef".into()));};
 if let Some(scalars)=InlineScalars::from_registers(payload,&read)?{
  if host.send_inline_scalars(name,*domain,*slot,scalars,options)?{
   return Ok(());
  }
 }
 let payload=DirectArgs::read_with(payload,|reg|read(reg).cloned())?;
 host.send_inline(name,*domain,*slot,payload,options)
}
pub(crate) fn send_from_machine(
 host:Option<&dyn DirectSendHost>,
 name:&str,
 args:&[nested::Reg],
 options:&Options,
 machine:&mut Machine,
 move_mask:u64,
)->Result<(),Fault>{
 let host=host.ok_or_else(||Fault::InvalidValue("local Actor driver is not attached".into()))?;
 let Some((&receiver,payload))=args.split_first() else{return Err(Fault::InvalidValue("send needs ActorRef".into()));};
 let (domain,slot)={
  let Value::Record(receiver)=machine.read_ref(receiver)? else{return Err(Fault::InvalidValue("send needs ActorRef".into()));};
  let [Value::U64(domain),Value::U64(slot)]=receiver.as_slice() else{return Err(Fault::InvalidValue("invalid send ActorRef".into()));};
  (*domain,*slot)
 };
 if let Some(scalars)=InlineScalars::from_registers(payload,&|reg|machine.read_ref(reg))?{
  if host.send_inline_scalars(name,domain,slot,scalars,options)?{
   return Ok(());
  }
 }
 let payload=match payload{
  []=>DirectArgs::Empty,
  [reg]=>{
   let val=if (move_mask&(1u64<<1))!=0{machine.take_return(*reg)?}else{machine.read(*reg)?};
   DirectArgs::One(val)
  }
  many=>{
   let mut values=Vec::with_capacity(many.len());
   for (i,&reg) in many.iter().enumerate(){
    let arg_idx=i+1;
    let val=if arg_idx<64&&(move_mask&(1u64<<arg_idx))!=0{machine.take_return(reg)?}else{machine.read(reg)?};
    values.push(val);
   }
   DirectArgs::Many(values)
  }
 };
 host.send_inline(name,domain,slot,payload,options)
}
struct Waiting{ticket:AwaitTicket,carry:Vec<Value>,result:Option<Arc<ValueShape>>,bind_result:bool,next:usize,inline_dest:Option<nested::Reg>,inline_unit:bool,table_point:bool,retry_after_load:bool,fast_tcp_read:bool,fast_tcp_write:bool,inline_callee:Option<String>}
struct Parent{plan:Arc<OwnedPlan>,segment:usize,invocation:u64,ordinal:u64,waiting:Waiting,bytes:usize}
/// Logical positions only; diagnostics never copy captured/user values.
#[derive(Clone,Debug)]
pub struct FrameLocation{
 pub function:String,pub segment:usize,pub waiting_for:Option<String>,
 pub block:Option<usize>,pub operation:Option<usize>,pub precision:&'static str,
 pub file:Option<String>,pub line:Option<u32>,pub column:Option<u32>,
}
pub fn format_stacktrace(stack:&[FrameLocation])->String{
 use std::fmt::Write;
 let mut out=String::new();
 for (i,frame) in stack.iter().enumerate(){
  if i>0{out.push('\n');}
  let _=write!(out,"at {}",frame.function);
  if let (Some(block),Some(op))=(frame.block,frame.operation){
   let _=write!(out," (block {block}, op {op})");
  }else if let Some(callee)=&frame.waiting_for{
   let _=write!(out," (segment {}, awaiting {callee})",frame.segment);
  }else{
   let _=write!(out," (segment {})",frame.segment);
  }
  if let (Some(line),Some(col))=(frame.line,frame.column){
   if let Some(file)=&frame.file{
    let _=write!(out," [{file}:{line}:{col}]");
   }else{
    let _=write!(out," [{line}:{col}]");
   }
  }
 }
 out
}
pub(crate) trait SyncAwaitHost {
 fn try_sync_await(&mut self, callee: &str, args: &mut [Value]) -> Option<Option<Value>>;
}
impl<F: FnMut(&str, &mut [Value]) -> Option<Option<Value>>> SyncAwaitHost for F {
 fn try_sync_await(&mut self, callee: &str, args: &mut [Value]) -> Option<Option<Value>> { (self)(callee, args) }
}
pub struct Frame{
 #[cfg(test)] generic_jit_only:bool,
 strict_audit:bool,
 trace_terminal:bool,terminal_stack:Vec<FrameLocation>,
 lifetime:std::sync::OnceLock<Arc<AtomicBool>>,
 plan:Arc<OwnedPlan>,code:Arc<CodeImage>,machine:Option<crate::resumable_jit::FrameMachine>,segment:usize,
 invocation:u64,ordinal:u64,options:Options,
 waiting:Option<Waiting>,request:Option<AwaitRequest>,finished:bool,terminal_error:Option<Error>,
 stats:crate::eval::Stats,
 program:Option<Arc<OwnedProgram>>,parents:Vec<Parent>,parent_bytes:usize,output:Vec<u8>,output_used:usize,
 executable:Option<Arc<Executable>>,
 prepared_segments:Option<Arc<[crate::call_stack::Prepared]>>,
 spare_buffers:Option<crate::RegisterBuffers>,
 reusable:bool,
 keep_machine_across_await:bool,
 local_loop:Option<Box<local_send::Run>>,
 pending_partial_write:Option<cel_net::sockets::PartialWrite>,
 deadline_check_countdown:u8,
 fast_proc_wait:Option<AwaitTicket>,
 fast_stackless_wait:Option<(AwaitTicket,Option<nested::Reg>)>,
 native_fiber:Option<Box<ActiveNativeFiber>>,
 direct_jit:Option<Option<(HelperKind,Arc<crate::cranelift_jit::CompiledProgram>)>>,
}
struct ActiveNativeFiber{
 session:crate::cranelift_jit::fiber::NativeFiberSession,
 kind:HelperKind,
 base_depth:usize,
 base_mem:usize,
 /// `None` for a segment-level fiber; `Some(dest)` for a helper-call fiber.
 helper_dest:Option<Option<nested::Reg>>,
 pending_io_reply:crate::cranelift_jit::fiber::FiberIoReply,
}
fn is_acyclic(func:&nested::Function)->bool{
 let n=func.blocks.len();
 if n==0{return true;}
 let mut state=vec![0u8;n];
 let mut stack=Vec::with_capacity(n*2);
 stack.push((0usize,false));
 while let Some((node,exiting))=stack.pop(){
  if exiting{state[node]=2;continue;}
  match state[node]{2=>continue,1=>return false,_=>{}}
  state[node]=1;
  stack.push((node,true));
  if let Some(ft)=func.blocks[node].fault_target{
   if ft.0>=n||state[ft.0]==1{return false;}
   if state[ft.0]==0{stack.push((ft.0,false));}
  }
  match func.blocks[node].exit.as_ref(){
   Some(nested::Exit::Jump(b))=>{
    if b.0>=n||state[b.0]==1{return false;}
    if state[b.0]==0{stack.push((b.0,false));}
   }
   Some(nested::Exit::Branch{yes,no,..})=>{
    for b in [yes.0,no.0]{
     if b>=n||state[b]==1{return false;}
     if state[b]==0{stack.push((b,false));}
    }
   }
   _=>{}
  }
 }
 true
}
fn has_heap_container_shape(shape:&celc_mir::sum_layout::ValueShape)->bool{
 use celc_mir::sum_layout::ValueShape;
 match shape{
  ValueShape::Vector(_)|ValueShape::Map(_)|ValueShape::Binary|ValueShape::Text|ValueShape::HeapText=>true,
  ValueShape::Struct{fields,..}=>fields.iter().any(|(_,f)|has_heap_container_shape(f)),
  ValueShape::Option(inner)=>has_heap_container_shape(inner),
  ValueShape::Result(ok,err)=>has_heap_container_shape(ok)||has_heap_container_shape(err),
  ValueShape::Enum{variants,..}=>variants.iter().any(|(_,p)|p.as_ref().is_some_and(has_heap_container_shape)),
  _=>false,
 }
}
fn touches_heap_container(func:&nested::Function)->bool{
 func.kinds.iter().any(has_heap_container_shape)
}
#[derive(Clone,Copy,PartialEq,Eq,PartialOrd,Ord)]
enum HelperKind{
 Pure=0,
 ClockOnly=1,
 TablePointReadOnly=2,
 TablePointBounded=3,
 TablePoint=4,
 DirectTcpIo=5,
 DirectProcIo=6,
 Ineligible=7,
}
fn is_read_only_table_point(callee:&str)->bool{
 let Some(point)=celc_async_mir::owned::table_point(callee) else{return false;};
 match point.module{
  "table"=>matches!(point.operation,"get"|"get_versioned"|"len"|"used_bytes"|"whereis"|"get_counter"|"scan"),
  "ordered_set_table"=>matches!(point.operation,"get"|"get_versioned"|"len"|"used_bytes"|"whereis"|"get_counter"|"first"|"last"|"next"|"prev"|"range"|"prefix"),
  "bag_table"|"duplicate_bag_table"=>matches!(point.operation,"contains"|"count"|"len"|"used_bytes"|"whereis"|"lookup"),
  "zset_table"=>matches!(point.operation,"zscore"|"zcard"|"len"|"used_bytes"|"zrank"|"zrevrank"|"zrange"|"zrevrange"|"zrange_by_score"|"whereis"),
  "cache_table"=>matches!(point.operation,"ttl"|"len"|"used_bytes"|"stats"|"whereis"),
  "ets"=>matches!(point.operation,"len"|"used_bytes"|"lookup"|"lookup_versioned"|"lookup_versioned_typed"|"lookup_element"|"member"|"count"|"first"|"last"|"next"|"prev"|"range"|"tab2list"|"lookup_element_u64"|"member_u64"|"select_filter"|"select_filter_page"|"select_count_filter"|"info"|"size"|"whereis"),
  "atomic"=>matches!(point.operation,"load_u64"|"load_i64"|"load_bool"|"array_load_u64"|"array_load_i64"|"array_len"),
  "persistent_term"=>matches!(point.operation,"get"|"entries"|"info"),
  "process_dict"=>matches!(point.operation,"get"|"size"),
  _=>false,
 }
}

fn is_small_bounded_table_loop(function:&nested::Function)->bool{
 let mut has_table_point=false;
 let mut consts:std::collections::HashMap<nested::Reg,u64>=std::collections::HashMap::new();
 for block in &function.blocks{
  for op in &block.operations{
   match op{
    nested::Op::Const{dest,value:Value::U64(v)}=>{consts.insert(*dest,*v);}
    nested::Op::Const{dest,value:Value::I64(v)} if *v>=0=>{consts.insert(*dest,*v as u64);}
    nested::Op::Call{name,..}|nested::Op::CallUnit{name,..}=>{
     if let Some(callee)=celc_async_mir::owned::table_point_callee(name){
      if !celc_async_mir::owned::table_point(callee).is_some_and(|p|p.module=="process_clock"){
       has_table_point=true;
      }
     }
    }
    _=>{}
   }
  }
 }
 if !has_table_point{return false;}
 let mut back_headers:Vec<usize>=Vec::new();
 for (bi,block) in function.blocks.iter().enumerate(){
  let targets:[Option<usize>;2]=match &block.exit{
   Some(nested::Exit::Jump(t))=>[Some(t.0),None],
   Some(nested::Exit::Branch{yes,no,..})=>[Some(yes.0),Some(no.0)],
   _=>[None,None],
  };
  for t in targets.into_iter().flatten(){
   if t<=bi && !back_headers.contains(&t){back_headers.push(t);}
  }
 }
 if back_headers.is_empty(){return false;}
 for hdr in back_headers{
  let block=&function.blocks[hdr];
  let Some(nested::Exit::Branch{condition,..})=&block.exit else{return false;};
  let Some((iv,lim_reg,inclusive))=block.operations.iter().rev().find_map(|op|match op{
   nested::Op::Binary{dest,op:nested::Binary::Less,left,right} if *dest==*condition=>Some((*left,*right,false)),
   nested::Op::Binary{dest,op:nested::Binary::LessEqual,left,right} if *dest==*condition=>Some((*left,*right,true)),
   _=>None,
  }) else{return false;};
  let Some(&limit)=consts.get(&lim_reg) else{return false;};
  let Some(phi_sources)=block.operations.iter().find_map(|op|match op{
   nested::Op::Phi{dest,sources} if *dest==iv=>Some(sources.as_slice()),
   _=>None,
  }) else{return false;};
  if phi_sources.len()!=2{return false;}
  let (init_reg,step_reg)=if phi_sources[0].0.0<hdr && phi_sources[1].0.0>=hdr{
   (phi_sources[0].1,phi_sources[1].1)
  }else if phi_sources[1].0.0<hdr && phi_sources[0].0.0>=hdr{
   (phi_sources[1].1,phi_sources[0].1)
  }else{
   return false;
  };
  let Some(&start)=consts.get(&init_reg) else{return false;};
  let mut step_ok=false;
  for b in &function.blocks[hdr..]{
   for op in &b.operations{
    if let nested::Op::Binary{dest,op:nested::Binary::Add,left,right}=op{
     if *dest==step_reg{
      let delta=if *left==iv{consts.get(right).copied()}else if *right==iv{consts.get(left).copied()}else{None};
      if let Some(d)=delta{
       if d>=1{
        let span=limit.saturating_sub(start).saturating_add(u64::from(inclusive));
        if span/d<=128{step_ok=true;}
       }
      }
     }
    }
   }
  }
  if !step_ok{return false;}
 }
 true
}
#[derive(Clone,Copy)]
struct EntryMeta{
 kind:HelperKind,
 acyclic:bool,
 has_print:bool,
 has_direct_send:bool,
 touches_heap:bool,
}
struct HelperJit{
 plan:Arc<OwnedPlan>,
 seg_count:usize,
 index:HashMap<String,usize>,
 helper_meta:Vec<EntryMeta>,
 seg_meta:Vec<EntryMeta>,
 cache:crate::cranelift_jit::EntryCache,
 one_shot:bool,
}
impl HelperJit{
 fn new(plan:Arc<OwnedPlan>,one_shot:bool)->Self{
  let segments=plan.segments();
  let helpers=plan.helpers();
  let is_c1m_plan=segments.iter().map(|s|&s.function).chain(helpers.iter()).any(|f|{
   f.blocks.iter().flat_map(|b|&b.operations).any(|op|match op{
    nested::Op::Call{name,..}|nested::Op::CallUnit{name,..}=>celc_async_mir::owned::inline_proc_callee(name).is_some(),
    _=>false,
   })
  });
  let mut index=HashMap::with_capacity(helpers.len());
  for (i,func) in helpers.iter().enumerate(){
   index.insert(func.name.clone(),i);
  }
  let mut helper_meta:Vec<EntryMeta>=helpers.iter().map(|func|EntryMeta{
   kind:HelperKind::Pure,
   acyclic:is_acyclic(func),
   has_print:false,
   has_direct_send:false,
   touches_heap:touches_heap_container(func),
  }).collect();
  let mut edges:Vec<Vec<usize>>=vec![Vec::new();helpers.len()];
  for (i,func) in helpers.iter().enumerate(){
   if func.recoverable
    || !func.captures.is_empty()
    || celc_async_mir::owned::is_direct_local_op(&func.name)
    || celc_parser::runtime_primitives::is_local_actor(&func.name)
    || celc_async_mir::owned::inline_packet4_callee(&func.name).is_some()
    || celc_async_mir::owned::inline_proc_callee(&func.name).is_some()
   {
    helper_meta[i].kind=HelperKind::Ineligible;
    continue;
   }
   for block in &func.blocks{
    for op in &block.operations{
     let name=match op{
      nested::Op::Call{name,..}|nested::Op::CallUnit{name,..}=>name.as_str(),
      _=>continue,
     };
     if let Some(callee)=celc_async_mir::owned::table_point_callee(name){
      let k=if celc_async_mir::owned::table_point(callee).is_some_and(|p|p.module=="process_clock"){
       HelperKind::ClockOnly
      }else if is_read_only_table_point(callee){
       HelperKind::TablePointReadOnly
      }else{
       HelperKind::TablePoint
      };
      if k>helper_meta[i].kind{helper_meta[i].kind=k;}
     }else if let Some(callee)=celc_async_mir::owned::inline_proc_callee(name){
      let k=if celc_async_mir::owned::is_suspending_proc_callee(callee){
       HelperKind::DirectProcIo
      }else{
       HelperKind::TablePoint
      };
      if k>helper_meta[i].kind{helper_meta[i].kind=k;}
     }else if let Some(p4)=celc_async_mir::owned::inline_packet4_callee(name){
      if matches!(
       p4,
        celc_async_mir::builtins::TCP_READ
         |celc_async_mir::builtins::TCP_WRITE
         |celc_async_mir::builtins::TCP_CLOSE
         |celc_async_mir::builtins::TCP_SET_NODELAY
         |celc_async_mir::builtins::TCP_CONNECT
         |celc_async_mir::builtins::DNS_RESOLVE
         |celc_async_mir::builtins::STORE_GET
         |celc_async_mir::builtins::STORE_READ
         |celc_async_mir::builtins::STORE_PUT
         |celc_async_mir::builtins::STORE_APPEND
         |celc_async_mir::builtins::STORE_REMOVE
         |celc_async_mir::builtins::UDP_SEND
         |celc_async_mir::builtins::UDP_RECV
         |celc_async_mir::builtins::WS_SEND
         |celc_async_mir::builtins::WS_RECV
         |celc_async_mir::builtins::HTTP2_REQUEST
         |celc_async_mir::builtins::HTTP2_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST
         |celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP2_READ_REQUEST
         |celc_async_mir::builtins::HTTP2_READ_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP2_RESPOND
         |celc_async_mir::builtins::HTTP2_RESPOND_TIMEOUT
         |celc_async_mir::builtins::HTTP3_REQUEST
         |celc_async_mir::builtins::HTTP3_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST
         |celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP3_READ_REQUEST
         |celc_async_mir::builtins::HTTP3_READ_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP3_RESPOND
         |celc_async_mir::builtins::HTTP3_RESPOND_TIMEOUT
      ){
       if HelperKind::DirectTcpIo>helper_meta[i].kind{helper_meta[i].kind=HelperKind::DirectTcpIo;}
      }else if is_c1m_plan && p4==celc_async_mir::builtins::SLEEP_MS{
       if HelperKind::DirectProcIo>helper_meta[i].kind{helper_meta[i].kind=HelperKind::DirectProcIo;}
      }else{
       helper_meta[i].kind=HelperKind::Ineligible;
      }
     }else if let Some(&callee_idx)=index.get(name){
      edges[i].push(callee_idx);
     }else if celc_async_mir::owned::is_direct_send(name){
      helper_meta[i].has_direct_send=true;
      if HelperKind::TablePoint>helper_meta[i].kind{helper_meta[i].kind=HelperKind::TablePoint;}
     }else if is_print(name){
      helper_meta[i].has_print=true;
     }else if func.const_table(name).is_some()
      || celc_parser::value_builtins::ValueBuiltin::from_name(name).is_some()
      || celc_mir::heap_codec::is_builtin(name)
      || celc_mir::codecs::is_builtin(name)
      || nested::exc_intrinsic_signature(name).is_some()
     {
      // Pure local intrinsic
     }else{
      helper_meta[i].kind=HelperKind::Ineligible;
     }
    }
   }
  }
  // Detect all call-graph cycles (self and mutual recursion) via 3-color DFS
  // so cyclic helper groups are never misclassified as acyclic.
  fn check_call_graph_acyclic(
   u: usize,
   edges: &[Vec<usize>],
   local_acyclic: &[bool],
   state: &mut [u8],
  ) -> bool {
   match state[u] {
    2 => return true,
    1 | 3 => return false,
    _ => {}
   }
   state[u] = 1;
   let mut ok = local_acyclic[u];
   for &v in &edges[u] {
    if !check_call_graph_acyclic(v, edges, local_acyclic, state) {
     ok = false;
    }
   }
   state[u] = if ok { 2 } else { 3 };
   ok
  }
  let local_acyclic: Vec<bool> = helper_meta.iter().map(|m| m.acyclic).collect();
  let mut dfs_state = vec![0u8; helpers.len()];
  for (i, meta) in helper_meta.iter_mut().enumerate().take(helpers.len()) {
   meta.acyclic = check_call_graph_acyclic(i, &edges, &local_acyclic, &mut dfs_state);
  }
  // Propagate helper metadata along call edges (monotone fixed point).
  let mut changed=true;
  while changed{
   changed=false;
   for i in 0..helpers.len(){
    let mut k=helper_meta[i].kind;
    let mut p=helper_meta[i].has_print;
    let mut ds=helper_meta[i].has_direct_send;
    if k==HelperKind::Ineligible{continue;}
    for &callee in &edges[i]{
     if helper_meta[callee].kind>k{k=helper_meta[callee].kind;}
     if helper_meta[callee].has_print{p=true;}
     if helper_meta[callee].has_direct_send{ds=true;}
    }
    if k>helper_meta[i].kind || p!=helper_meta[i].has_print || ds!=helper_meta[i].has_direct_send{
     helper_meta[i].kind=k;
     helper_meta[i].has_print=p;
     helper_meta[i].has_direct_send=ds;
     changed=true;
    }
   }
  }
  let mut seg_meta=Vec::with_capacity(segments.len());
  for seg in segments{
   let mut acyclic=is_acyclic(&seg.function);
   let bounded_table=is_small_bounded_table_loop(&seg.function);
   let mut touches_heap=touches_heap_container(&seg.function);
   let mut kind=HelperKind::Pure;
   let mut has_print=false;
   let mut has_direct_send=false;
   if kind!=HelperKind::Ineligible{
    for block in &seg.function.blocks{
     for op in &block.operations{
      let name=match op{
       nested::Op::Call{name,..}|nested::Op::CallUnit{name,..}=>name.as_str(),
       _=>continue,
      };
      if let Some(callee)=celc_async_mir::owned::table_point_callee(name){
       let k=if celc_async_mir::owned::table_point(callee).is_some_and(|p|p.module=="process_clock"){
        HelperKind::ClockOnly
       }else if is_read_only_table_point(callee){
        HelperKind::TablePointReadOnly
       }else if bounded_table{
        HelperKind::TablePointBounded
       }else{
        HelperKind::TablePoint
       };
       if k>kind{kind=k;}
      }else if celc_async_mir::owned::is_direct_send(name){
       has_direct_send=true;
       if HelperKind::TablePoint>kind{kind=HelperKind::TablePoint;}
      }else if is_print(name){
       has_print=true;
      }else if let Some(callee)=celc_async_mir::owned::inline_proc_callee(name){
       let k=if celc_async_mir::owned::is_suspending_proc_callee(callee){
        HelperKind::DirectProcIo
       }else{
        HelperKind::TablePoint
       };
       if k>kind{kind=k;}
      }else if let Some(p4)=celc_async_mir::owned::inline_packet4_callee(name){
       if matches!(
        p4,
        celc_async_mir::builtins::TCP_READ
         |celc_async_mir::builtins::TCP_WRITE
         |celc_async_mir::builtins::TCP_CLOSE
         |celc_async_mir::builtins::TCP_SET_NODELAY
         |celc_async_mir::builtins::TCP_CONNECT
         |celc_async_mir::builtins::DNS_RESOLVE
         |celc_async_mir::builtins::STORE_GET
         |celc_async_mir::builtins::STORE_READ
         |celc_async_mir::builtins::STORE_PUT
         |celc_async_mir::builtins::STORE_APPEND
         |celc_async_mir::builtins::STORE_REMOVE
         |celc_async_mir::builtins::UDP_SEND
         |celc_async_mir::builtins::UDP_RECV
         |celc_async_mir::builtins::WS_SEND
         |celc_async_mir::builtins::WS_RECV
         |celc_async_mir::builtins::HTTP2_REQUEST
         |celc_async_mir::builtins::HTTP2_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST
         |celc_async_mir::builtins::HTTP2_ACCEPT_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP2_READ_REQUEST
         |celc_async_mir::builtins::HTTP2_READ_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP2_RESPOND
         |celc_async_mir::builtins::HTTP2_RESPOND_TIMEOUT
         |celc_async_mir::builtins::HTTP3_REQUEST
         |celc_async_mir::builtins::HTTP3_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST
         |celc_async_mir::builtins::HTTP3_ACCEPT_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP3_READ_REQUEST
         |celc_async_mir::builtins::HTTP3_READ_REQUEST_TIMEOUT
         |celc_async_mir::builtins::HTTP3_RESPOND
         |celc_async_mir::builtins::HTTP3_RESPOND_TIMEOUT
       ){
        if HelperKind::DirectTcpIo>kind{kind=HelperKind::DirectTcpIo;}
       }else if is_c1m_plan && p4==celc_async_mir::builtins::SLEEP_MS{
        if HelperKind::DirectProcIo>kind{kind=HelperKind::DirectProcIo;}
       }else{
        kind=HelperKind::Ineligible;
       }
      }else if name==nested::STACKTRACE || name==nested::CODE_APPLY
       || crate::nif::parse_nif_callee(name).is_some()
       || celc_async_mir::owned::is_direct_local_op(name)
       || celc_parser::runtime_primitives::is_local_actor(name)
      {
       kind=HelperKind::Ineligible;
      }else if let Some(&hi)=index.get(name){
       if helper_meta[hi].kind>kind{kind=helper_meta[hi].kind;}
       if helper_meta[hi].has_print{has_print=true;}
       if helper_meta[hi].has_direct_send{has_direct_send=true;}
       if helper_meta[hi].touches_heap{touches_heap=true;}
       if !helper_meta[hi].acyclic{acyclic=false;}
      }
     }
    }
   }
   if has_direct_send && !touches_heap {
    kind=HelperKind::Ineligible;
   }
   if kind==HelperKind::TablePoint && acyclic{
    kind=HelperKind::TablePointBounded;
   }
   seg_meta.push(EntryMeta{kind,acyclic,has_print,has_direct_send,touches_heap});
  }
  let seg_count=segments.len();
  let cache=crate::cranelift_jit::EntryCache::new(seg_count+helpers.len());
  Self{plan,seg_count,index,helper_meta,seg_meta,cache,one_shot}
 }
 fn lookup(&self,callee:&str)->Option<(usize,&nested::Function)>{
  if let Some(&hi)=self.index.get(callee){
   return Some((self.seg_count+hi,&self.plan.helpers()[hi]));
  }
  self.plan.segments().iter().enumerate()
   .find(|(_,s)|s.function.name==callee)
   .map(|(si,s)|(si,&s.function))
 }
 fn compiled_arc(&self,name:&str)->Option<(EntryMeta,Arc<crate::cranelift_jit::CompiledProgram>)>{
  let &idx=self.index.get(name)?;
  let meta=self.helper_meta[idx];
  if matches!(meta.kind,HelperKind::Ineligible|HelperKind::DirectTcpIo|HelperKind::DirectProcIo)||(self.one_shot&&meta.acyclic){return None;}
  self.cache.require_arc(name,|callee|self.lookup(callee)).ok().map(|compiled|(meta,compiled))
 }
 fn compiled_segment_arc(&self,segment:usize)->Option<(EntryMeta,Arc<crate::cranelift_jit::CompiledProgram>)>{
  let meta=*self.seg_meta.get(segment)?;
  if meta.kind==HelperKind::Ineligible||(self.one_shot&&meta.acyclic){return None;}
  let seg_name=self.plan.segments()[segment].function.name.as_str();
  self.cache.require_arc(seg_name,|callee|self.lookup(callee)).ok().map(|compiled|(meta,compiled))
 }
}
pub(crate) struct DirectPureJit{
 pub(crate) compiled:Arc<crate::cranelift_jit::CompiledProgram>,
 pub(crate) seg_name:Arc<str>,
 pub(crate) arg_count:usize,
 pub(crate) has_output:bool,
}
pub struct Executable{
 program:Arc<OwnedProgram>,machines:HashMap<String,Arc<[crate::call_stack::Prepared]>>,
 helper_jits:HashMap<String,Arc<HelperJit>>,
 local_loop:Option<Arc<local_send::Plan>>,
 entry_plan:Option<Arc<OwnedPlan>>,
 entry_machines:Option<Arc<[crate::call_stack::Prepared]>>,
 entry_helper_jit:Option<Arc<HelperJit>>,
}
impl Executable{
 pub(crate) fn native_enabled(&self)->bool{false}
 pub(crate) fn is_direct_pure_acyclic_eligible(&self)->bool{
  if self.native_enabled(){return false;}
  let Some(hj)=self.helper_jits.get(self.program.entry().name()) else{return false;};
  hj.seg_meta.len()==1
   &&matches!(hj.plan.segments().first().map(|s|&s.exit),Some(SegmentExit::Complete))
   &&hj.seg_meta.first().is_some_and(|meta|meta.kind==HelperKind::Pure&&meta.acyclic&&!meta.has_print&&!hj.one_shot)
 }
 pub(crate) fn direct_pure_acyclic_jit(&self,arg_count:usize,has_output:bool)->Option<DirectPureJit>{
  if !self.is_direct_pure_acyclic_eligible(){return None;}
  let hj=self.helper_jits.get(self.program.entry().name())?;
  let (_meta,compiled)=hj.compiled_segment_arc(0)?;
  let seg_name:Arc<str>=hj.plan.segments()[0].function.name.as_str().into();
  Some(DirectPureJit{compiled,seg_name,arg_count,has_output})
 }
 pub(crate) fn is_inline_host_entry_eligible(&self)->bool{
  !self.native_enabled()
   &&self.helper_jits.get(self.program.entry().name()).is_some_and(|hj|{
    hj.seg_meta.len()==1
     &&matches!(hj.plan.segments().first().map(|s|&s.exit),Some(SegmentExit::Complete))
     &&hj.seg_meta.first().is_some_and(|meta|{
      !meta.has_direct_send && matches!(
       meta.kind,
       HelperKind::Pure
        |HelperKind::ClockOnly
        |HelperKind::TablePointReadOnly
        |HelperKind::TablePointBounded
        |HelperKind::TablePoint
      )&&!meta.has_print
     })
   })
 }
 pub(crate) fn entry_owned_plan(&self)->Option<&Arc<OwnedPlan>>{
  self.entry_plan.as_ref()
 }
 pub(crate) fn direct_inline_host_acyclic_jit(&self)->Option<(Arc<crate::cranelift_jit::CompiledProgram>,Arc<str>)>{
  if !self.is_inline_host_entry_eligible(){return None;}
  let hj=self.helper_jits.get(self.program.entry().name())?;
  let meta=hj.seg_meta.first()?;
  if !meta.acyclic{return None;}
  let (_meta,compiled)=hj.compiled_segment_arc(0)?;
  let seg_name:Arc<str>=hj.plan.segments()[0].function.name.as_str().into();
  Some((compiled,seg_name))
 }

 /// All default Actor segments are compiled during preparation.
 #[deprecated(note="Actor JIT now starts at the first instruction and ignores promotion thresholds")]
 pub fn set_jit_promotion_threshold(&self,_threshold:u64){}

 pub fn is_jit_compiled(&self,name:&str)->bool{
  self.machines.get(name).is_some_and(|segments|segments.iter().any(|segment|segment.jit.is_compiled()))
 }
}
impl Frame{
 pub(crate) fn diagnostic_stack(&self)->Vec<FrameLocation>{
  if !self.terminal_stack.is_empty(){return self.terminal_stack.clone();}
  let position=|plan:&OwnedPlan,segment:usize,waiting:bool|{
   let seg=&plan.segments()[segment];
   let loc=if waiting{seg.await_loc}else{None};
   FrameLocation{
    function:crate::service_events::clipped(plan.name(),512),segment,
    waiting_for:if waiting{match &seg.exit{SegmentExit::Await{callee,..}=>Some(crate::service_events::clipped(callee,512)),_=>None}}else{None},
    block:None,operation:None,precision:"segment",
    file:seg.function.file.clone(),line:loc.map(|l|l.line),column:loc.map(|l|l.column),
   }
  };
  let mut stack=self.parents.iter().skip(self.parents.len().saturating_sub(63)).map(|parent|position(&parent.plan,parent.segment,true)).collect::<Vec<_>>();
  if let Some(machine)=&self.machine{
   let locations=machine.diagnostic_locations();let count=locations.len();
   for(index,(function,block,operation,file,loc))in locations.into_iter().enumerate(){
    let function=if function.starts_with("__cel_owned_async_segment"){crate::service_events::clipped(self.plan.name(),512)}else{function};
    stack.push(FrameLocation{
     function,segment:self.segment,waiting_for:if index+1==count{self.waiting.as_ref().and_then(|w|w.inline_callee.as_deref().or(w.fast_tcp_read.then_some(celc_async_mir::builtins::TCP_READ)).or(w.fast_tcp_write.then_some(celc_async_mir::builtins::TCP_WRITE))).map(|c|crate::service_events::clipped(c,512))}else{None},block:Some(block),operation:Some(operation),
     precision:if index+1<count{"continuation"}else if self.is_native(){"native-checkpoint"}else{"jit-operation"},
     file,line:loc.map(|l|l.line),column:loc.map(|l|l.column),
    });
   }
  }
  else{stack.push(position(&self.plan,self.segment,self.waiting.is_some()||self.fast_proc_wait.is_some()||self.fast_stackless_wait.is_some()));}
  if stack.len()>64{stack.drain(..stack.len()-64);}stack
 }
 pub fn set_strict_audit(&mut self,strict:bool){self.strict_audit=strict;}
 pub(crate) fn trace_terminal(&mut self){self.trace_terminal=true;}
 pub(crate) fn is_native(&self)->bool{false}
 pub(crate) fn turn_id(&self)->u64{self.parents.first().map_or(self.invocation,|parent|parent.invocation)}
 pub(crate) fn event_version(&self)->(u64,u32,[u8;32]){(self.code.version,self.code.state_schema,self.code.release_id)}
 pub(crate) fn can_rebind(&self,next:&Executable)->bool{
  self.parked()&&self.program.as_deref().is_some_and(|old|old==next.program.as_ref())
 }
 pub(crate) fn parked(&self)->bool{!self.finished&&self.native_fiber.is_none()&&(self.fast_stackless_wait.is_some()||self.waiting.as_ref().is_some_and(|w|self.machine.is_none()||w.inline_dest.is_some()||w.inline_unit))&&self.request.is_none()}
 pub(crate) fn rebind(&mut self,next:Arc<Executable>,image:Arc<CodeImage>){
  debug_assert!(self.can_rebind(&next));
  self.plan=Arc::clone(&next.program.functions()[self.plan.name()]);
  for parent in &mut self.parents{parent.plan=Arc::clone(&next.program.functions()[parent.plan.name()]);}
  self.prepared_segments=next.machines.get(self.plan.name()).cloned();
  if let Some(machine)=&mut self.machine{
   let prepared=self.prepared_segments.as_ref().and_then(|segments|segments.get(self.segment));
   machine.rebind_prepared(Arc::clone(&image),prepared);
  }
  self.code=image;self.program=Some(Arc::clone(&next.program));self.executable=Some(next);
 }
}
impl Executable{
 pub fn prepare(program:Arc<OwnedProgram>)->Result<Arc<Self>,Error>{
  let native_jit=std::env::var("CEL_EXPERIMENTAL_ACTOR_NATIVE_JIT").as_deref()!=Ok("0");
  Self::prepare_inner(program,native_jit,false)
 }
 pub(crate) fn prepare_one_shot(program:Arc<OwnedProgram>)->Result<Arc<Self>,Error>{
  let native_jit=std::env::var("CEL_EXPERIMENTAL_ACTOR_NATIVE_JIT").as_deref()!=Ok("0");
  Self::prepare_inner(program,native_jit,true)
 }
 #[cfg(test)]
 fn prepare_with_actor_native_jit(program:Arc<OwnedProgram>,native_jit:bool)->Result<Arc<Self>,Error>{
  Self::prepare_inner(program,native_jit,false)
 }
 fn prepare_inner(program:Arc<OwnedProgram>,native_jit:bool,one_shot:bool)->Result<Arc<Self>,Error>{
  program.verify().map_err(|error|Error::Plan(error.0))?;
  let mut machines=HashMap::new();
  let mut helper_jits=HashMap::new();
  for (name,plan) in program.functions(){
   let helper_jit=native_jit.then(||Arc::new(HelperJit::new(Arc::clone(plan),one_shot)));
   let cache=Arc::new(crate::resumable_jit::Cache::with_segments_one_shot(
    plan.segments().iter().map(|s|s.function.name.clone()),one_shot));
   let helpers=plan.helpers().iter().map(|f|(f.name.clone(),Arc::new(f.clone()))).collect::<HashMap<_,_>>();
   let mut segments=Vec::with_capacity(plan.segments().len());
   for segment in plan.segments(){
    let function=Arc::new(segment.function.clone());let mut table=helpers.clone();
    table.insert(function.name.clone(),Arc::clone(&function));
    let mut prepared=Machine::prepare_functions(function,Arc::new(table),true)?;
    // Always defer Cranelift resumable JIT compilation until first execution
    // (`take_jit_body` populates the segment `OnceLock` on demand).
    prepared.jit=Arc::clone(&cache);
    segments.push(prepared);
   }
   machines.insert(name.clone(),Arc::<[crate::call_stack::Prepared]>::from(segments));
   if let Some(hj)=helper_jit{helper_jits.insert(name.clone(),hj);}
  }
  let entry_name=program.entry().name();
  let entry_plan=program.functions().get(entry_name).cloned();
  let entry_machines=machines.get(entry_name).cloned();
  let entry_helper_jit=helper_jits.get(entry_name).cloned();
  let mut e=Arc::new(Self{program,machines,helper_jits,local_loop:None,entry_plan,entry_machines,entry_helper_jit});
  let fused=local_send::Plan::prepare(&e);
  Arc::get_mut(&mut e).expect("unpublished executable").local_loop=fused;
  Ok(e)
 }
 pub fn program(&self)->&OwnedProgram{&self.program}
}
fn fresh_invocation()->Result<u64,Error>{
 const BLOCK:u64=256;
 static NEXT:AtomicU64=AtomicU64::new(1);
 thread_local!{
  static CACHE:std::cell::Cell<(u64,u64)>=const{std::cell::Cell::new((0,0))};
 }
 let reserve=|amount:u64|->Result<(u64,u64),Error>{
  let start=NEXT.try_update(Ordering::Relaxed,Ordering::Relaxed,|n|{
   if n==u64::MAX{None}else{Some(n.saturating_add(amount))}
  }).map_err(|_|Error::TicketExhausted)?;
  Ok((start,start.saturating_add(amount)))
 };
 CACHE.try_with(|cache|{
  let (mut start,mut end)=cache.get();
  if start==end{(start,end)=reserve(BLOCK)?;}
  cache.set((start+1,end));
  Ok(start)
 }).unwrap_or_else(|_|reserve(1).map(|(start,_)|start))
}
fn make_machine(code:Arc<CodeImage>,plan:&OwnedPlan,segment:usize,parameters:Vec<Value>,executable:Option<&Executable>,buffers:crate::RegisterBuffers)->Result<Machine,Error>{
 let _profile=crate::perf::Span::new(crate::perf::Stage::MachineBuild);
 if let Some(executable)=executable{
  let prepared=executable.machines.get(plan.name()).and_then(|segments|segments.get(segment)).ok_or_else(||Error::Plan("prepared segment missing".into()))?;
  return Machine::with_prepared_functions_reusing(code,prepared,parameters,true,buffers).map_err(Error::from);
 }
 let segment=plan.segments().get(segment).ok_or_else(||Error::Plan("Owned async segment out of range".into()))?;
 let function=Arc::new(segment.function.clone());
 let mut functions=plan.helpers().iter().map(|function|(function.name.clone(),Arc::new(function.clone()))).collect::<HashMap<_,_>>();
 functions.insert(function.name.clone(),Arc::clone(&function));
 Machine::with_output_functions_owned(code,function,Arc::new(functions),parameters).map_err(Error::from)
}
pub(crate) fn boundary_bytes<'a>(values:impl IntoIterator<Item=&'a Value>)->Result<usize,Error>{
 let mut bytes=0usize;
 for value in values{
  bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?)
   .ok_or_else(||Error::Machine(Fault::InvalidValue("Owned async boundary logical byte count overflow".into())))?;
 }
 Ok(bytes)
}
fn values_budget<'a>(values:impl IntoIterator<Item=&'a Value>)->Result<u64,Error>{
 Ok(1+(boundary_bytes(values)? as u64)/64)
}
pub(crate) fn control(options:&Options)->Result<(),Error>{
 if options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire)){return Err(Error::Cancelled);}
 if options.deadline.is_some_and(|deadline|Instant::now()>=deadline){return Err(Error::DeadlineExceeded);}
 if let Some(fault)=options.shared.as_ref().and_then(|budget|budget.failure()){return Err(Error::Machine(fault));}
 Ok(())
}
enum FrameParams<'a>{Borrowed(&'a [Value]),Owned(Vec<Value>)}
impl<'a> FrameParams<'a>{
 fn as_slice(&self)->&[Value]{match self{Self::Borrowed(s)=>s,Self::Owned(v)=>v}}
 fn into_vec(self)->Vec<Value>{match self{Self::Borrowed(s)=>s.to_vec(),Self::Owned(v)=>v}}
 fn into_rejected(self)->Vec<Value>{match self{Self::Borrowed(_)=>Vec::new(),Self::Owned(v)=>v}}
}
impl Frame{
 pub fn new(code:Arc<CodeImage>,plan:Arc<OwnedPlan>,parameters:&[Value],options:Options)->Result<Self,Error>{
  Self::create(code,plan,FrameParams::Borrowed(parameters),options,None,false,crate::RegisterBuffers::default()).map_err(|(e,_)|e)
 }
 fn create(code:Arc<CodeImage>,plan:Arc<OwnedPlan>,parameters:FrameParams<'_>,options:Options,executable:Option<Arc<Executable>>,trusted_params:bool,buffers:crate::RegisterBuffers)->Result<Self,(Error,Vec<Value>)>{
  if let Err(e)=control(&options){return Err((e,parameters.into_rejected()));}
  if options.max_depth==0{return Err((Error::DepthExceeded,parameters.into_rejected()));}
  if options.max_memory_bytes==0{return Err((Error::MemoryExceeded,parameters.into_rejected()));}
  if executable.is_none(){let _profile=crate::perf::Span::new(crate::perf::Stage::PlanVerify);if let Err(error)=plan.verify(){return Err((Error::Plan(error.0),parameters.into_rejected()));}}
  let slice=parameters.as_slice();
  if slice.len()!=plan.parameters().len(){return Err((Error::ReplyType("Owned async parameter count mismatch".into()),parameters.into_rejected()));}
  let mut initial=0usize;
  for (shape,value) in plan.parameters().iter().zip(slice){
   if !trusted_params{
    if let Err(e)=shape.validate_value(value){return Err((Error::ReplyType(e.0),parameters.into_rejected()));}
   }
   let bytes=match crate::eval::logical_value_bytes(value){Ok(b)=>b,Err(e)=>return Err((e.into(),parameters.into_rejected()))};
   initial=match initial.checked_add(bytes){
    Some(sum)=>sum,
    None=>return Err((Error::Machine(Fault::InvalidValue("Owned async boundary logical byte count overflow".into())),parameters.into_rejected())),
   };
  }
  let loading=1+(initial as u64)/64;
  let Some(initial)=initial.checked_mul(2).and_then(|bytes|bytes.checked_add(plan.segments()[0].function.kinds.len()*
   (std::mem::size_of::<Option<Value>>()+std::mem::size_of::<usize>()))) else{return Err((Error::MemoryExceeded,parameters.into_rejected()));};
  if initial>options.max_memory_bytes{return Err((Error::MemoryExceeded,parameters.into_rejected()));}
  let machine=match make_machine(Arc::clone(&code),&plan,0,parameters.into_vec(),executable.as_deref(),buffers){Ok(m)=>m,Err(e)=>return Err((e,Vec::new()))};
  if let Err(e)=control(&options){return Err((e,Vec::new()));}
  let invocation=if executable.is_some()&&plan.segments().len()==1&&matches!(plan.segments()[0].exit,SegmentExit::Complete){0}else{match fresh_invocation(){Ok(id)=>id,Err(e)=>return Err((e,Vec::new()))}};
  let prepared_segments=executable.as_ref().and_then(|exe|exe.machines.get(plan.name()).cloned());
  Ok(Self{lifetime:std::sync::OnceLock::new(),plan,code,machine:Some(machine.into()),segment:0,invocation,ordinal:0,
   options,waiting:None,request:None,finished:false,terminal_error:None,
   stats:crate::eval::Stats{fuel_used:loading,max_depth:1,peak_memory_bytes:initial,..Default::default()},
   program:executable.as_ref().map(|executable|Arc::clone(&executable.program)),executable,prepared_segments,parents:Vec::new(),parent_bytes:0,output:Vec::new(),output_used:0,spare_buffers:None,reusable:false,keep_machine_across_await:false,local_loop:None,pending_partial_write:None,deadline_check_countdown:0,fast_proc_wait:None,fast_stackless_wait:None,native_fiber:None,direct_jit:None,#[cfg(test)] generic_jit_only:false,strict_audit:false,trace_terminal:false,terminal_stack:vec![]})
 }
 /// Execute declared async bodies using an explicit, budget-sharing stack.
 /// Frame::new retains its low-level external-intent behavior.
 pub fn with_program(code:Arc<CodeImage>,program:Arc<OwnedProgram>,parameters:&[Value],options:Options)->Result<Self,Error>{
  Self::with_executable(code,Executable::prepare(program)?,parameters,options)
 }
 pub fn with_executable(code:Arc<CodeImage>,executable:Arc<Executable>,parameters:&[Value],options:Options)->Result<Self,Error>{
  let entry=Arc::clone(executable.entry_plan.as_ref().ok_or_else(||Error::Plan("missing async entry".into()))?);
  Self::create(code,entry,FrameParams::Borrowed(parameters),options,Some(executable),false,crate::RegisterBuffers::default()).map_err(|(e,_)|e)
 }
 pub(crate) fn with_executable_owned_reusing(code:Arc<CodeImage>,executable:Arc<Executable>,parameters:Vec<Value>,options:Options,buffers:crate::RegisterBuffers)->Result<Self,(Error,Vec<Value>)>{
  let Some(entry)=executable.entry_plan.clone() else{
   return Err((Error::Plan("missing async entry".into()),parameters));
  };
  Self::create(code,entry,FrameParams::Owned(parameters),options,Some(executable),true,buffers)
 }
 pub(crate) fn take_spare_buffers(&mut self)->Option<crate::RegisterBuffers>{
  self.spare_buffers.take()
 }
 /// Fast-start or reuse an owned C1M `.cer` process `Frame` without allocating a `5.3 KiB`
 /// `FrameMachine` whenever `NativeFiberSession::start_proc_io` succeeds directly.
 pub(crate) fn with_executable_proc_direct(
  code:Arc<CodeImage>,
  executable:Arc<Executable>,
  mut parameters:Vec<Value>,
  options:Options,
  live_hint:usize,
 )->Result<Self,(Error,Vec<Value>)>{
  let Some(plan)=executable.entry_plan.clone() else{
   return Err((Error::Plan("missing async entry".into()),parameters));
  };
  let prepared_segments=executable.entry_machines.clone();
  if crate::cranelift_jit::fiber::can_acquire_proc_fiber(live_hint)
   && plan.segments().len()==1
   && matches!(plan.segments()[0].exit,SegmentExit::Complete)
   && !options.shared.as_ref().is_some_and(|b|b.is_control())
  {
   if let Some((meta,compiled_arc))=executable.entry_helper_jit.as_ref().and_then(|hj|hj.compiled_segment_arc(0)){
    let send_ok=!meta.has_direct_send||(meta.touches_heap&&options.shared.is_none()&&options.shared_output.is_none());
    if send_ok && meta.kind==HelperKind::DirectProcIo {
     if let Ok(inv)=fresh_invocation(){
      let entry_fn_arc=prepared_segments.as_ref()
       .and_then(|s|s.first())
       .map(|p|Arc::clone(p.entry_function()))
       .unwrap_or_else(||Arc::new(plan.segments()[0].function.clone()));
      let jit_opts=crate::eval::Options{
       max_depth:options.max_depth,
       max_memory_bytes:options.max_memory_bytes,
       max_output_bytes:options.available_output(0),
       cancel:options.cancel.clone(),
       deadline:options.deadline,
      };
      let cached_jit=Some(Some((HelperKind::DirectProcIo,Arc::clone(&compiled_arc))));
      match crate::cranelift_jit::fiber::NativeFiberSession::start_proc_io(
       compiled_arc,entry_fn_arc,parameters,jit_opts,(inv,0,code.version,code.release_id),live_hint,
      ){
       Ok(session)=>{
        let program=Some(Arc::clone(&executable.program));
        return Ok(Self{
         lifetime:std::sync::OnceLock::new(),plan,code,machine:None,segment:0,invocation:inv,ordinal:0,
         options,waiting:None,request:None,finished:false,terminal_error:None,
         stats:crate::eval::Stats{fuel_used:1,max_depth:1,peak_memory_bytes:64,..Default::default()},
         program,executable:Some(executable),prepared_segments,parents:Vec::new(),parent_bytes:0,
         output:Vec::new(),output_used:0,spare_buffers:None,reusable:true,keep_machine_across_await:true,
         local_loop:None,pending_partial_write:None,deadline_check_countdown:63,fast_proc_wait:None,
         fast_stackless_wait:None,
         native_fiber:Some(Box::new(ActiveNativeFiber{
          session,kind:HelperKind::DirectProcIo,base_depth:0,base_mem:0,helper_dest:None,
          pending_io_reply:crate::cranelift_jit::fiber::FiberIoReply::None,
         })),
         direct_jit:cached_jit,#[cfg(test)] generic_jit_only:false,strict_audit:false,trace_terminal:false,terminal_stack:vec![],
        });
       }
       Err(recovered)=>parameters=recovered,
      }
     }
    }
   }
  }
  Self::create(code,plan,FrameParams::Owned(parameters),options,Some(executable),true,crate::RegisterBuffers::default())
 }

 /// Recycle all internal buffers of a finished or dehydrated `Frame` into worker TLS pools.
 pub(crate) fn recycle_all_buffers(&mut self){
  self.native_fiber=None;
  self.local_loop=None;
  self.fast_proc_wait=None;
  self.fast_stackless_wait=None;
  self.waiting=None;
  self.request=None;
  self.pending_partial_write=None;
  self.parents.clear();
  self.parent_bytes=0;
  self.output.clear();
  self.output_used=0;
  if let Some(mut m)=self.machine.take(){
   m.take_buffers().recycle();
  }
  if let Some(b)=self.spare_buffers.take(){
   b.recycle();
  }
 }

 /// Reinitialize a pooled `Frame` shell in-place for a newly spawned C1M `.cer` process
 /// (`0` HashMap lookups and `0` `parameters.clone()` when reusing the same `Executable`!).
 pub(crate) fn reinit_proc_direct(
  &mut self,
  code:Arc<CodeImage>,
  executable:Arc<Executable>,
  mut parameters:Vec<Value>,
  options:Options,
  live_hint:usize,
 )->Result<(),(Error,Vec<Value>)>{
  self.recycle_all_buffers();
  if crate::cranelift_jit::fiber::can_acquire_proc_fiber(live_hint)
   && Arc::ptr_eq(&self.code,&code)
   && self.executable.as_ref().is_some_and(|e|Arc::ptr_eq(e,&executable))
  {
   if let Some(Some((HelperKind::DirectProcIo,compiled_arc)))=self.direct_jit.as_ref().cloned(){
    if let Ok(inv)=fresh_invocation(){
     let entry_fn_arc=self.prepared_segments.as_ref()
      .and_then(|s|s.first())
      .map(|p|Arc::clone(p.entry_function()))
      .unwrap_or_else(||Arc::new(self.plan.segments()[0].function.clone()));
     let jit_opts=crate::eval::Options{
      max_depth:options.max_depth,
      max_memory_bytes:options.max_memory_bytes,
      max_output_bytes:options.available_output(0),
      cancel:options.cancel.clone(),
      deadline:options.deadline,
     };
     match crate::cranelift_jit::fiber::NativeFiberSession::start_proc_io(
      compiled_arc,entry_fn_arc,parameters,jit_opts,(inv,0,code.version,code.release_id),live_hint,
     ){
      Ok(session)=>{
       self.segment=0;
       self.invocation=inv;
       self.ordinal=0;
       self.options=options;
       self.finished=false;
       self.terminal_error=None;
       self.deadline_check_countdown=63;
       self.fast_proc_wait=None;
       self.fast_stackless_wait=None;
       self.stats=crate::eval::Stats{fuel_used:1,max_depth:1,peak_memory_bytes:64,..Default::default()};
       self.native_fiber=Some(Box::new(ActiveNativeFiber{
        session,kind:HelperKind::DirectProcIo,base_depth:0,base_mem:0,helper_dest:None,
        pending_io_reply:crate::cranelift_jit::fiber::FiberIoReply::None,
       }));
       return Ok(());
      }
      Err(recovered)=>parameters=recovered,
     }
    }
   }
  }
  let fresh=Self::with_executable_proc_direct(code,executable,parameters,options,live_hint)?;
  *self=fresh;
  Ok(())
 }

 pub(crate) fn has_native_fiber(&self)->bool{
  self.native_fiber.is_some()
 }

 pub(crate) fn scrub_mounted_proc(&mut self, clean_leaf: &mut bool) {
  self.native_fiber=None;
  self.local_loop=None;
  self.fast_proc_wait=None;
  self.fast_stackless_wait=None;
  self.waiting=None;
  self.request=None;
  self.pending_partial_write=None;
  self.parents.clear();
  self.parent_bytes=0;
  self.output.clear();
  self.output_used=0;
  self.finished=false;
  self.terminal_error=None;
  if let Some(fm)=&mut self.machine{
   fm.for_jit().scrub_mounted_for_pool(clean_leaf);
  }
 }

 pub(crate) fn reset_mounted_proc_spawn(
  &mut self,
  code:&Arc<CodeImage>,
  executable:&Arc<Executable>,
  arg0:Value,
  options:&Options,
  clean_leaf:&mut bool,
 )->Result<(),Error>{
  self.scrub_mounted_proc(clean_leaf);
  if !Arc::ptr_eq(&self.code,code){self.code=Arc::clone(code);}
  if !self.executable.as_ref().is_some_and(|e|Arc::ptr_eq(e,executable)){
   let plan=executable.entry_plan.clone().ok_or_else(||Error::Plan("missing async entry".into()))?;
   let prepared_segments=executable.entry_machines.clone().ok_or_else(||Error::Plan("missing prepared segments".into()))?;
   self.plan=plan;
   self.program=Some(Arc::clone(&executable.program));
   self.executable=Some(Arc::clone(executable));
   self.prepared_segments=Some(prepared_segments);
  }
  let prepared=self.prepared_segments.as_ref().and_then(|s|s.first()).ok_or_else(||Error::Plan("missing entry segment 0".into()))?;
  if let Some(fm)=&mut self.machine{
   fm.for_jit().reset_single_arg_prepared_in_place(code,prepared,arg0,clean_leaf).map_err(Error::from)?;
  }else{
   let m=Machine::with_prepared_functions_reusing(
    Arc::clone(code),prepared,vec![arg0],true,crate::RegisterBuffers::default(),
   ).map_err(Error::from)?;
   self.machine=Some(m.into());
   *clean_leaf=false;
  }
  self.segment=0;
  self.invocation=1;
  self.ordinal=0;
  self.options=options.clone();
  self.deadline_check_countdown=63;
  self.stats=crate::eval::Stats{fuel_used:1,max_depth:1,peak_memory_bytes:64,..Default::default()};
  self.reusable=true;
  self.keep_machine_across_await=true;
  Ok(())
 }

 #[allow(clippy::too_many_arguments)]
 pub(crate) fn mount_parked_proc_in_place<F>(
  &mut self,
  code:&Arc<CodeImage>,
  executable:&Arc<Executable>,
  options:&Options,
  segment:u16,
  frames_inline:&[crate::call_stack::CompactFrameMeta;2],
  frame_count:u8,
  frames_overflow:&[crate::call_stack::CompactFrameMeta],
  clean_leaf:&mut bool,
  load_regs:F,
 )->Result<AwaitTicket,Error>
 where
  F:FnOnce(&mut dyn FnMut(u8,u16,Value)->Result<(),Fault>)->Result<(),Fault>,
 {
  self.scrub_mounted_proc(clean_leaf);
  if !Arc::ptr_eq(&self.code,code){self.code=Arc::clone(code);}
  if !self.executable.as_ref().is_some_and(|e|Arc::ptr_eq(e,executable)){
   let plan=executable.entry_plan.clone().ok_or_else(||Error::Plan("missing async entry".into()))?;
   let prepared_segments=executable.entry_machines.clone().ok_or_else(||Error::Plan("missing prepared segments".into()))?;
   self.plan=plan;
   self.program=Some(Arc::clone(&executable.program));
   self.executable=Some(Arc::clone(executable));
   self.prepared_segments=Some(prepared_segments);
  }
  let seg_idx=segment as usize;
  if self.machine.is_none(){
   let prepared=self.prepared_segments.as_ref().and_then(|s|s.get(seg_idx)).ok_or_else(||Error::Plan("dehydrated segment out of range".into()))?;
   let mut live_regs=Vec::new();
   load_regs(&mut |fi,ri,val|{live_regs.push((fi,ri,val));Ok(())}).map_err(Error::from)?;
   let dm=crate::call_stack::DehydratedMachine{
    frames_inline:*frames_inline,
    frame_count,
    frames_overflow:frames_overflow.to_vec(),
    live_regs,
   };
   let (m,inline_dest,_)=Machine::rehydrate_sparse(
    Arc::clone(code),prepared,dm,crate::RegisterBuffers::default(),
   ).map_err(Error::from)?;
   self.machine=Some(m.into());
   *clean_leaf=false;
   let ticket=AwaitTicket{invocation:1,ordinal:1,version:code.version,release:code.release_id};
   self.segment=seg_idx;
   self.invocation=1;
   self.ordinal=1;
   self.options=options.clone();
   self.fast_stackless_wait=Some((ticket,inline_dest));
   self.stats=crate::eval::Stats{fuel_used:0,max_depth:1,peak_memory_bytes:64,..Default::default()};
   self.reusable=true;
   self.keep_machine_across_await=true;
   return Ok(ticket);
  }
  let prepared=self.prepared_segments.as_ref().and_then(|s|s.get(seg_idx)).ok_or_else(||Error::Plan("dehydrated segment out of range".into()))?;
  let fm=self.machine.as_mut().unwrap();
  let inline_dest=fm.for_jit().mount_sparse_in_place(
   code,prepared,frames_inline,frame_count,frames_overflow,clean_leaf,load_regs,
  ).map_err(Error::from)?;
  let ticket=AwaitTicket{invocation:1,ordinal:1,version:code.version,release:code.release_id};
  self.segment=seg_idx;
  self.invocation=1;
  self.ordinal=1;
  if self.options.max_depth != options.max_depth
   || self.options.max_memory_bytes != options.max_memory_bytes
   || self.options.max_output_bytes != options.max_output_bytes
   || self.options.deadline != options.deadline
   || self.options.cancel.is_some() != options.cancel.is_some()
   || self.options.shared.is_some() != options.shared.is_some()
  {
   self.options=options.clone();
  }
  self.fast_stackless_wait=Some((ticket,inline_dest));
  self.stats=crate::eval::Stats{fuel_used:0,max_depth:1,peak_memory_bytes:64,..Default::default()};
  self.reusable=true;
  self.keep_machine_across_await=true;
  Ok(ticket)
 }

 pub(crate) fn extract_parked_proc_in_place<F>(
  &mut self,
  frames_inline:&mut [crate::call_stack::CompactFrameMeta;2],
  frames_overflow:&mut Vec<crate::call_stack::CompactFrameMeta>,
  clean_leaf:&mut bool,
  emit_reg:F,
 )->Option<(u16,u8)>
 where
  F:FnMut(u8,u16,Value),
 {
  if self.finished
   || self.native_fiber.is_some()
   || !self.parents.is_empty()
   || self.local_loop.is_some()
   || self.pending_partial_write.is_some()
   || !self.output.is_empty()
   || self.request.is_some()
  {
   return None;
  }
  let inline_dest=if let Some((_,dest))=self.fast_stackless_wait{
   dest
  }else{
   let waiting=self.waiting.as_ref()?;
   if (!waiting.inline_unit && waiting.inline_dest.is_none())
    || waiting.table_point
    || waiting.fast_tcp_read
    || waiting.fast_tcp_write
    || waiting.retry_after_load
   {
    return None;
   }
   waiting.inline_dest
  };
  let seg_u16=u16::try_from(self.segment).ok()?;
  let prepared=self.prepared_segments.as_ref()?.get(self.segment)?;
  let fm=self.machine.as_mut()?;
  let total_frames=fm.for_jit().extract_sparse_in_place(
   prepared,inline_dest,frames_inline,frames_overflow,clean_leaf,emit_reg,
  )?;
  self.fast_stackless_wait=None;
  self.waiting=None;
  Some((seg_u16,total_frames))
 }

 pub(crate) fn try_dehydrate_parked_proc(
  &mut self,
 )->Option<(u16,crate::call_stack::DehydratedMachine)>{
  if self.finished
   || self.native_fiber.is_some()
   || !self.parents.is_empty()
   || self.local_loop.is_some()
   || self.pending_partial_write.is_some()
   || !self.output.is_empty()
   || self.request.is_some()
  {
   return None;
  }
  let inline_dest=if let Some((_,dest))=self.fast_stackless_wait{
   dest
  }else{
   let waiting=self.waiting.as_ref()?;
   if (!waiting.inline_unit && waiting.inline_dest.is_none())
    || waiting.table_point
    || waiting.fast_tcp_read
    || waiting.fast_tcp_write
    || waiting.retry_after_load
   {
    return None;
   }
   waiting.inline_dest
  };
  let seg_u16=u16::try_from(self.segment).ok()?;
  let prepared=self.prepared_segments.as_ref()?.get(self.segment)?;
  let mut fm=self.machine.take()?;
  match fm.for_jit().try_dehydrate_sparse(prepared,inline_dest){
   Some((dehydrated,leaf_bufs))=>{
    leaf_bufs.recycle();
    if let Some(sp)=self.spare_buffers.take(){sp.recycle();}
    self.fast_stackless_wait=None;
    self.waiting=None;
    Some((seg_u16,dehydrated))
   }
   None=>{
    self.machine=Some(fm);
    None
   }
  }
 }

 #[allow(dead_code)]
 pub(crate) fn rehydrate_parked_proc(
  &mut self,
  code:Arc<CodeImage>,
  executable:Arc<Executable>,
  options:Options,
  segment:u16,
  dehydrated:crate::call_stack::DehydratedMachine,
  fuel_accounted:u64,
 )->Result<AwaitTicket,Error>{
  self.recycle_all_buffers();
  let plan=executable.entry_plan.clone()
   .ok_or_else(||Error::Plan("missing async entry".into()))?;
  let prepared_segments=executable.entry_machines.clone()
   .ok_or_else(||Error::Plan("missing prepared segments".into()))?;
  let seg_idx=segment as usize;
  let prepared=prepared_segments.get(seg_idx).ok_or_else(||Error::Plan("dehydrated segment out of range".into()))?;
  let (machine,inline_dest,_leaf_tid)=Machine::rehydrate_sparse(
   Arc::clone(&code),prepared,dehydrated,crate::RegisterBuffers::default(),
  ).map_err(Error::from)?;
  let inv=fresh_invocation()?;
  let ticket=AwaitTicket{invocation:inv,ordinal:1,version:code.version,release:code.release_id};
  self.plan=plan;
  self.code=code;
  self.machine=Some(machine.into());
  self.segment=seg_idx;
  self.invocation=inv;
  self.ordinal=1;
  self.options=options;
  self.fast_stackless_wait=Some((ticket,inline_dest));
  self.waiting=None;
  self.request=None;
  self.finished=false;
  self.terminal_error=None;
  self.stats=crate::eval::Stats{fuel_used:fuel_accounted,max_depth:1,peak_memory_bytes:64,..Default::default()};
  self.program=Some(Arc::clone(&executable.program));
  self.executable=Some(executable);
  self.prepared_segments=Some(prepared_segments);
  self.reusable=true;
  self.keep_machine_across_await=true;
  Ok(ticket)
 }
 pub(crate) fn set_reusable(&mut self,yes:bool){self.reusable=yes;}
 pub(crate) fn set_keep_machine_across_await(&mut self,yes:bool){self.keep_machine_across_await=yes;}
 #[allow(dead_code)]
 pub(crate) fn park_idle(&mut self){self.recycle_machine();}
 pub(crate) fn is_single_segment_complete(executable:&Executable)->bool{
  !executable.native_enabled()
   &&executable.program.entry().segments().len()==1
   &&matches!(executable.program.entry().segments()[0].exit,SegmentExit::Complete)
 }
 /// A reused frame runs the next message under that message's own options
 /// (inherited quota/deadline), exactly like a freshly constructed frame.
 pub(crate) fn adopt_options(&mut self,options:&Options){self.options=options.clone();}
 pub(crate) fn try_run_pure_acyclic_jit_direct(&mut self,state:&[Value],args:&[Value],options:&Options,budget:u32,send_host:Option<&dyn DirectSendHost>)->Option<Poll>{
  #[cfg(test)]
  if self.generic_jit_only{return None;}
  if self.strict_audit||self.trace_terminal||budget<64{return None;}
  if !self.parents.is_empty()||self.plan.segments().len()!=1||!matches!(self.plan.segments()[0].exit,SegmentExit::Complete){return None;}
  if control(options).is_err(){return None;}
  if self.direct_jit.is_none(){
   let resolved=self.executable.as_ref()
    .and_then(|exe|exe.helper_jits.get(self.plan.name()))
    .and_then(|hj|hj.compiled_segment_arc(0))
    .filter(|(meta,_)|matches!(meta.kind,HelperKind::Pure|HelperKind::TablePointReadOnly|HelperKind::TablePointBounded)&&!meta.has_print)
    .map(|(meta,c)|(meta.kind,c));
   self.direct_jit=Some(resolved);
  }
  let (seg_kind,compiled)=self.direct_jit.as_ref().and_then(|o|o.as_ref()).filter(|(k,_)|matches!(k,HelperKind::Pure|HelperKind::TablePointReadOnly|HelperKind::TablePointBounded))?;
  let side_effectful=*seg_kind==HelperKind::TablePointBounded;
  let needs_host=matches!(seg_kind,HelperKind::TablePointReadOnly|HelperKind::TablePointBounded);
  if needs_host&&send_host.is_none(){return None;}
  let seg_name=self.plan.segments()[0].function.name.as_str();
  let jit_opts=crate::eval::Options{
   max_depth:options.max_depth,
   max_memory_bytes:options.max_memory_bytes,
   max_output_bytes:options.max_output_bytes,
   cancel:None,
   deadline:options.deadline,
  };
  let host_arg=if needs_host{send_host}else{None};
  let quantum_limit=(!side_effectful).then_some(u64::from(budget));
  let outcome=compiled.run_with_host_split(
   seg_name,state,args,&jit_opts,host_arg,false,quantum_limit,
   ||crate::eval::Outcome{
    reply:None,output:Vec::new(),stats:crate::eval::Stats::default(),
    error:Some(crate::eval::Error::InvalidPlan("stackless fallback".into())),
   },
  );
  let outcome=outcome?;
  if let Some(err)=outcome.error{
   if side_effectful{
    self.stats=crate::eval::Stats{
     fuel_used:outcome.stats.fuel_used.max(1),
     steps:outcome.stats.fuel_used,
     max_depth:outcome.stats.max_depth.max(1),
     peak_memory_bytes:outcome.stats.peak_memory_bytes,
     backend:"cranelift-jit",
     jit_frames:"native-stack",
     ..Default::default()
    };
    let mapped=match err{
     crate::eval::Error::DepthExceeded=>Error::DepthExceeded,
     crate::eval::Error::MemoryExceeded=>Error::MemoryExceeded,
     crate::eval::Error::OutputExceeded=>Error::OutputExceeded,
     crate::eval::Error::Cancelled=>Error::Cancelled,
     crate::eval::Error::DeadlineExceeded=>Error::DeadlineExceeded,
     crate::eval::Error::ShutdownTimeout=>Error::DeadlineExceeded,
     crate::eval::Error::Runtime(fault)=>Error::Machine(fault),
     crate::eval::Error::InvalidValue(m)=>Error::Machine(Fault::InvalidValue(m)),
     crate::eval::Error::InvalidPlan(m)=>Error::Plan(m),
    };
    return Some(Poll::Failed(mapped));
   }
   return None;
  }
  if !outcome.output.is_empty(){return None;}
  self.stats=crate::eval::Stats{
   fuel_used:outcome.stats.fuel_used.max(1),
   steps:outcome.stats.fuel_used,
   max_depth:outcome.stats.max_depth.max(1),
   peak_memory_bytes:outcome.stats.peak_memory_bytes,
   backend:"cranelift-jit",
   jit_frames:"native-stack",
   ..Default::default()
  };
  Some(Poll::Complete(outcome.reply))
 }
 pub(crate) fn try_run_pure_acyclic_jit_direct_in_place(&mut self,state:&mut [Value],args:&[Value],options:&Options,budget:u32,send_host:Option<&dyn DirectSendHost>)->Option<Poll>{
  #[cfg(test)]
  if self.generic_jit_only{return None;}
  if self.strict_audit||self.trace_terminal||budget<64{return None;}
  if !self.parents.is_empty()||self.plan.segments().len()!=1||!matches!(self.plan.segments()[0].exit,SegmentExit::Complete){return None;}
  if control(options).is_err(){return None;}
  if self.direct_jit.is_none(){
   let resolved=self.executable.as_ref()
    .and_then(|exe|exe.helper_jits.get(self.plan.name()))
    .and_then(|hj|hj.compiled_segment_arc(0))
    .filter(|(meta,_)|matches!(meta.kind,HelperKind::Pure|HelperKind::TablePointReadOnly|HelperKind::TablePointBounded)&&!meta.has_print)
    .map(|(meta,c)|(meta.kind,c));
   self.direct_jit=Some(resolved);
  }
  let (seg_kind,compiled)=self.direct_jit.as_ref().and_then(|o|o.as_ref()).filter(|(k,_)|matches!(k,HelperKind::Pure|HelperKind::TablePointReadOnly|HelperKind::TablePointBounded))?;
  let side_effectful=*seg_kind==HelperKind::TablePointBounded;
  let needs_host=matches!(seg_kind,HelperKind::TablePointReadOnly|HelperKind::TablePointBounded);
  if needs_host&&send_host.is_none(){return None;}
  let seg_name=self.plan.segments()[0].function.name.as_str();
  let jit_opts=crate::eval::Options{
   max_depth:options.max_depth,
   max_memory_bytes:options.max_memory_bytes,
   max_output_bytes:options.max_output_bytes,
   cancel:None,
   deadline:options.deadline,
  };
  let host_arg=if needs_host{send_host}else{None};
  let quantum_limit=(!side_effectful).then_some(u64::from(budget));
  let outcome=compiled.run_direct_sync_reply(seg_name,state,args,&jit_opts,host_arg,quantum_limit)?;
  if let Some(err)=outcome.error{
   if side_effectful{
    self.stats=crate::eval::Stats{
     fuel_used:outcome.stats.fuel_used.max(1),
     steps:outcome.stats.fuel_used,
     max_depth:outcome.stats.max_depth.max(1),
     peak_memory_bytes:outcome.stats.peak_memory_bytes,
     backend:"cranelift-jit",
     jit_frames:"native-stack",
     ..Default::default()
    };
    let mapped=match err{
     crate::eval::Error::DepthExceeded=>Error::DepthExceeded,
     crate::eval::Error::MemoryExceeded=>Error::MemoryExceeded,
     crate::eval::Error::OutputExceeded=>Error::OutputExceeded,
     crate::eval::Error::Cancelled=>Error::Cancelled,
     crate::eval::Error::DeadlineExceeded=>Error::DeadlineExceeded,
     crate::eval::Error::ShutdownTimeout=>Error::DeadlineExceeded,
     crate::eval::Error::Runtime(fault)=>Error::Machine(fault),
     crate::eval::Error::InvalidValue(m)=>Error::Machine(Fault::InvalidValue(m)),
     crate::eval::Error::InvalidPlan(m)=>Error::Plan(m),
    };
    return Some(Poll::Failed(mapped));
   }
   return None;
  }
  if !outcome.output.is_empty(){return None;}
  self.stats=crate::eval::Stats{
   fuel_used:outcome.stats.fuel_used.max(1),
   steps:outcome.stats.fuel_used,
   max_depth:outcome.stats.max_depth.max(1),
   peak_memory_bytes:outcome.stats.peak_memory_bytes,
   backend:"cranelift-jit",
   jit_frames:"native-stack",
   ..Default::default()
  };
  Some(Poll::Complete(outcome.reply))
 }
 pub(crate) fn try_run_pure_acyclic_jit_slim_in_place(&mut self,slim:&mut crate::cranelift_jit::proc_stackless::NativeSlimState,args:&[Value],options:&Options,budget:u32,send_host:Option<&dyn DirectSendHost>)->Option<Poll>{
  #[cfg(test)]
  if self.generic_jit_only{return None;}
  if self.strict_audit||self.trace_terminal||budget<64{return None;}
  if !self.parents.is_empty()||self.plan.segments().len()!=1||!matches!(self.plan.segments()[0].exit,SegmentExit::Complete){return None;}
  if control(options).is_err(){return None;}
  if self.direct_jit.is_none(){
   let resolved=self.executable.as_ref()
    .and_then(|exe|exe.helper_jits.get(self.plan.name()))
    .and_then(|hj|hj.compiled_segment_arc(0))
    .filter(|(meta,_)|matches!(meta.kind,HelperKind::Pure|HelperKind::TablePointReadOnly|HelperKind::TablePointBounded)&&!meta.has_print)
    .map(|(meta,c)|(meta.kind,c));
   self.direct_jit=Some(resolved);
  }
  let (seg_kind,compiled)=self.direct_jit.as_ref().and_then(|o|o.as_ref()).filter(|(k,_)|matches!(k,HelperKind::Pure|HelperKind::TablePointReadOnly|HelperKind::TablePointBounded))?;
  let side_effectful=*seg_kind==HelperKind::TablePointBounded;
  let needs_host=matches!(seg_kind,HelperKind::TablePointReadOnly|HelperKind::TablePointBounded);
  if needs_host&&send_host.is_none(){return None;}
  let seg_name=self.plan.segments()[0].function.name.as_str();
  let jit_opts=crate::eval::Options{
   max_depth:options.max_depth,
   max_memory_bytes:options.max_memory_bytes,
   max_output_bytes:options.max_output_bytes,
   cancel:None,
   deadline:options.deadline,
  };
  let host_arg=if needs_host{send_host}else{None};
  let quantum_limit=(!side_effectful).then_some(u64::from(budget));
  let outcome=compiled.run_direct_slim_sync_reply(seg_name,slim,args,&jit_opts,host_arg,quantum_limit)?;
  if let Some(err)=outcome.error{
   if side_effectful{
    self.stats=crate::eval::Stats{
     fuel_used:outcome.stats.fuel_used.max(1),
     steps:outcome.stats.fuel_used,
     max_depth:outcome.stats.max_depth.max(1),
     peak_memory_bytes:outcome.stats.peak_memory_bytes,
     backend:"cranelift-jit",
     jit_frames:"native-stack",
     ..Default::default()
    };
    let mapped=match err{
     crate::eval::Error::DepthExceeded=>Error::DepthExceeded,
     crate::eval::Error::MemoryExceeded=>Error::MemoryExceeded,
     crate::eval::Error::OutputExceeded=>Error::OutputExceeded,
     crate::eval::Error::Cancelled=>Error::Cancelled,
     crate::eval::Error::DeadlineExceeded=>Error::DeadlineExceeded,
     crate::eval::Error::ShutdownTimeout=>Error::DeadlineExceeded,
     crate::eval::Error::Runtime(fault)=>Error::Machine(fault),
     crate::eval::Error::InvalidValue(m)=>Error::Machine(Fault::InvalidValue(m)),
     crate::eval::Error::InvalidPlan(m)=>Error::Plan(m),
    };
    return Some(Poll::Failed(mapped));
   }
   return None;
  }
  if !outcome.output.is_empty(){return None;}
  self.stats=crate::eval::Stats{
   fuel_used:outcome.stats.fuel_used.max(1),
   steps:outcome.stats.fuel_used,
   max_depth:outcome.stats.max_depth.max(1),
   peak_memory_bytes:outcome.stats.peak_memory_bytes,
   backend:"cranelift-jit",
   jit_frames:"native-stack",
   ..Default::default()
  };
  Some(Poll::Complete(outcome.reply))
 }
 pub(crate) fn reset_reusable(&mut self,state:&[Value],args:&[Value],options:&Options)->Result<(),Error>{
  self.native_fiber=None;
  self.local_loop=None;
  control(options)?;
  let machine=self.machine.as_mut().ok_or_else(||Error::Plan("reusable machine missing".into()))?;
  let live=machine.for_jit().reset_single_segment(state,args)?;
  let loading=1+(live as u64)/64;
  // Reuse must charge the same logical reload cost as a fresh frame.
  let storage=self.plan.segments()[0].function.kinds.len()*(std::mem::size_of::<Option<Value>>()+std::mem::size_of::<usize>());
  let initial=live.saturating_mul(2).saturating_add(storage);
  if initial>options.max_memory_bytes{return Err(Error::MemoryExceeded);}
  self.segment=0;self.finished=false;self.terminal_error=None;
  self.fast_proc_wait=None;self.fast_stackless_wait=None;self.waiting=None;self.request=None;self.pending_partial_write=None;self.output.clear();self.output_used=0;
  self.stats=crate::eval::Stats{fuel_used:loading,max_depth:1,peak_memory_bytes:initial,..Default::default()};
  Ok(())
 }
 pub(crate) fn reset_reusable_owned(
  &mut self,
  state:&[Value],
  args:DirectArgs,
  options:&Options,
 )->Result<(),(Error,DirectArgs)>{
  self.native_fiber=None;
  self.local_loop=None;
  if let Err(err)=control(options){return Err((err,args));}
  let Some(machine)=self.machine.as_mut() else{
   return Err((Error::Plan("reusable machine missing".into()),args));
  };
  let storage=self.plan.segments()[0].function.kinds.len()*(std::mem::size_of::<Option<Value>>()+std::mem::size_of::<usize>());
  let (live,initial)=machine.for_jit().reset_single_segment_owned(state,args,options.max_memory_bytes,storage)?;
  let loading=1+(live as u64)/64;
  self.segment=0;self.finished=false;self.terminal_error=None;
  self.fast_proc_wait=None;self.fast_stackless_wait=None;self.waiting=None;self.request=None;self.pending_partial_write=None;self.output.clear();self.output_used=0;
  self.stats=crate::eval::Stats{fuel_used:loading,max_depth:1,peak_memory_bytes:initial,..Default::default()};
  Ok(())
 }
 pub(super) fn recycle_machine(&mut self){
  if let Some(mut machine)=self.machine.take(){
   let buffers=machine.take_buffers();
   let retained=buffers.registers.capacity()*std::mem::size_of::<Option<Value>>()
    +buffers.costs.capacity()*std::mem::size_of::<usize>();
   if retained>0&&retained<=64*1024{
    if let Some(previous)=self.spare_buffers.replace(buffers){previous.recycle();}
   }
  }
 }
 pub fn code_image(&self)->Arc<CodeImage>{Arc::clone(&self.code)}
 pub(crate) fn code_image_is(&self,image:&Arc<CodeImage>)->bool{Arc::ptr_eq(&self.code,image)}
 pub fn is_finished(&self)->bool{self.finished}
 pub fn statistics(&self)->crate::eval::Stats{self.stats}
 pub fn output(&self)->&[u8]{&self.output}
 pub fn take_output(&mut self)->Vec<u8>{std::mem::take(&mut self.output)}
 pub(crate) fn deadline(&self)->Option<Instant>{self.options.deadline}
 pub(crate) fn execution_options(&self)->Options{self.options.clone()}
 pub(crate) fn task_lifetime(&self)->std::sync::Weak<AtomicBool>{Arc::downgrade(self.lifetime.get_or_init(||Arc::new(AtomicBool::new(true))))}
 pub(crate) fn uses_budget(&self,budget:&Arc<SharedBudget>)->bool{self.options.shared.as_ref().is_some_and(|current|Arc::ptr_eq(current,budget))}
 pub(crate) fn uses_cancel_flag(&self,flag:&Arc<AtomicBool>)->bool{
  self.options.cancel.as_ref().is_some_and(|current|Arc::ptr_eq(current,flag))
 }
 pub(crate) fn set_cancel(&mut self,flag:Arc<AtomicBool>){
  self.options.cancel=Some(flag);
 }
 pub fn waiting_ticket(&self)->Option<AwaitTicket>{self.fast_proc_wait.or_else(||self.fast_stackless_wait.map(|(t,_)|t)).or_else(||self.waiting.as_ref().map(|waiting|waiting.ticket))}
 /// The host owns submission once this succeeds. There is no automatic
 /// resubmission, retry, remote delivery guarantee or hidden blocking I/O.
 pub fn take_request(&mut self)->Option<AwaitRequest>{
  if self.finished{return None;}
  if let Err(error)=self.check_control(){self.clear();self.finished=true;self.terminal_error=Some(error);return None;}
  self.request.take()
 }
 pub(crate) fn take_partial_write(&mut self)->Option<cel_net::sockets::PartialWrite>{
  self.pending_partial_write.take()
 }
 pub(crate) fn set_partial_write(&mut self,partial:cel_net::sockets::PartialWrite){
  self.pending_partial_write=Some(partial);
 }
 fn clear(&mut self){
  self.native_fiber=None;
  self.local_loop=None;
  if self.trace_terminal&&self.terminal_stack.is_empty(){self.terminal_stack=self.diagnostic_stack();}
  
  self.recycle_machine();
  self.fast_proc_wait=None;self.fast_stackless_wait=None;self.waiting=None;self.request=None;self.pending_partial_write=None;self.parents.clear();self.parent_bytes=0;
 }
 pub fn cancel(&mut self){
  if !self.finished{self.finished=true;self.clear();self.terminal_error=Some(Error::Cancelled);}
 }
 fn check_control(&self)->Result<(),Error>{
  control(&self.options)
 }
 fn check_control_throttled(&mut self)->Result<(),Error>{
  if self.options.cancel.as_ref().is_some_and(|flag|flag.load(Ordering::Acquire)){return Err(Error::Cancelled);}
  if let Some(deadline)=self.options.deadline{
   if self.deadline_check_countdown==0{
    self.deadline_check_countdown=63;
    if Instant::now()>=deadline{return Err(Error::DeadlineExceeded);}
   }else{
    self.deadline_check_countdown-=1;
   }
  }
  if let Some(fault)=self.options.shared.as_ref().and_then(|budget|budget.failure()){return Err(Error::Machine(fault));}
  Ok(())
 }
 fn fail(&mut self,error:Error)->Poll{
  let error=match error{
   Error::Machine(f)=>Error::Machine(f.normalize_uncaught_top_level()),
   other=>other,
  };
  self.finished=true;self.clear();Poll::Failed(error)
 }
 fn try_unwind_async_await(&mut self,error:&Error)->Option<Result<(),Error>>{
  use celc_mir::atom::AtomId;
  let (fault_ref,static_cls,static_rsn)=match error{
   Error::Machine(f)=>{
    let (sc,sr)=Machine::classify_catchable_fault(f)?;
    (Some(f),sc,sr)
   }
   Error::DepthExceeded if self.waiting.is_some()||!self.parents.is_empty()=>{
    (None,"error","system_limit")
   }
   _=>return None,
  };
  let direct_af=if self.waiting.is_some(){
   match self.plan.segments().get(self.segment).map(|s|&s.exit){
    Some(SegmentExit::Await{fault:Some(af),..})=>Some(af.clone()),
    _=>None,
   }
  }else{None};
  let parent_hit=if direct_af.is_none(){
   self.parents.iter().rev().enumerate().find_map(|(rev_i,p)|{
    match p.plan.segments().get(p.segment).map(|s|&s.exit){
     Some(SegmentExit::Await{fault:Some(af),..})=>Some((rev_i,af.clone())),
     _=>None,
    }
   })
  }else{None};
  if direct_af.is_none()&&parent_hit.is_none(){return None;}
  let af=direct_af.as_ref().or_else(||parent_hit.as_ref().map(|(_,f)|f)).unwrap();
  let (cls_atom,rsn_atom)=if let Some(Fault::Exception{class,reason})=fault_ref{
   let ca=match AtomId::try_intern(class){Ok(a)=>a,Err(_)=>return Some(Err(Error::MemoryExceeded))};
   let ra=match AtomId::try_intern(reason){Ok(a)=>a,Err(_)=>return Some(Err(Error::MemoryExceeded))};
   (ca,ra)
  }else{
   (AtomId::from(static_cls),AtomId::from(static_rsn))
  };
  let trace=if af.has_trace{
   format_stacktrace(&self.diagnostic_stack())
  }else{
   String::new()
  };
  let (af,carry)=if let Some(af)=direct_af{
   let waiting=self.waiting.take().unwrap();
   self.request=None;self.fast_proc_wait=None;self.fast_stackless_wait=None;
   (af,waiting.carry)
  }else{
   let (rev_i,af)=parent_hit.unwrap();
   self.native_fiber=None;
   self.recycle_machine();
   self.fast_proc_wait=None;self.fast_stackless_wait=None;self.waiting=None;self.request=None;
   for _ in 0..rev_i{
    let dropped=self.parents.pop().expect("intermediate async parent");
    self.parent_bytes-=dropped.bytes;
   }
   let parent=self.parents.pop().expect("catching async parent");
   self.parent_bytes-=parent.bytes;
   self.plan=parent.plan;
   self.segment=parent.segment;
   self.invocation=parent.invocation;
   self.ordinal=parent.ordinal;
   self.prepared_segments=self.executable.as_ref().and_then(|exe|exe.machines.get(self.plan.name()).cloned());
   (af,parent.waiting.carry)
  };
  let extra=if af.has_trace{3}else{2};
  let mut inputs=Vec::with_capacity(af.slots.len()+extra);
  let mut slots=af.slots.iter().copied().peekable();
  for (idx,val) in carry.into_iter().enumerate(){
   if slots.peek()==Some(&idx){inputs.push(val);slots.next();}
  }
  if slots.next().is_some(){
   return Some(Err(Error::Plan("async await fault projection out of range".into())));
  }
  inputs.push(Value::Atom(cls_atom));
  inputs.push(Value::Atom(rsn_atom));
  if af.has_trace{inputs.push(Value::Text(trace));}
  Some(self.load_segment(af.target,inputs))
 }
 fn fail_or_unwind(&mut self,error:Error)->Option<Poll>{
  match self.try_unwind_async_await(&error){
   Some(Ok(()))=>None,
   Some(Err(e))=>Some(self.fail(e)),
   None=>Some(self.fail(error)),
  }
 }
 fn try_catch_machine_error(&mut self,error:&Error,already_popped:bool)->Option<Result<(),Error>>{
  let machine=self.machine.as_mut()?;
  let fault=match error{
   Error::Machine(f)=>f.clone(),
   Error::DepthExceeded=>Fault::DepthExceeded,
   _=>return None,
  };
  match machine.try_catch_fault(&fault,already_popped){
   Ok(true)=>Some(Ok(())),
   Ok(false)=>None,
   Err(e)=>Some(Err(Error::Machine(e))),
  }
 }
 fn try_catch_dynamic_error(&mut self,error:&Error)->Option<Result<(),Error>>{
  if !self.machine.as_ref().is_some_and(|m|m.in_dynamic_module()){return None;}
  if matches!(
   error,
   Error::Cancelled|Error::DeadlineExceeded|Error::OutputExceeded|Error::AlreadyFinished
    |Error::Machine(Fault::Cancelled)|Error::Machine(Fault::DeadlineExceeded)|Error::Machine(Fault::AlreadyFinished)
  ){return None;}
  let message=match error{
   Error::Machine(fault)=>crate::eval::Error::from(fault.clone()).to_string(),
   Error::DepthExceeded=>crate::eval::Error::DepthExceeded.to_string(),
   Error::MemoryExceeded=>crate::eval::Error::MemoryExceeded.to_string(),
   Error::Plan(m)=>crate::eval::Error::InvalidPlan(m.clone()).to_string(),
   other=>format!("{other:?}"),
  };
  match self.machine.as_mut().unwrap().for_jit().unwind_dynamic_fault(message){
   Ok(true)=>Some(Ok(())),
   Ok(false)=>None,
   Err(e)=>Some(Err(Error::Machine(e))),
  }
 }
 fn charge(&mut self,work:u64)->Result<(),Error>{
  self.check_control_throttled()?;
  self.stats.fuel_used=self.stats.fuel_used.saturating_add(work);
  Ok(())
 }
 fn instruction_budget(&self,operation:Option<&nested::Op>)->Result<(u64,usize),Error>{
  let machine=self.machine.as_ref().ok_or_else(||Error::Plan("missing Owned async machine".into()))?;
  let mut bytes=0usize;
  if let Some(operation)=operation{
   let width=match operation{
    nested::Op::Call{name,..}|nested::Op::CallUnit{name,..}=>binary_reader_width(name),
    _=>None,
   };
   if let Some(width)=width{bytes=width;}else{
    if let nested::Op::Const{value,..}=operation{bytes=crate::eval::logical_value_bytes(value)?;}
    for reg in crate::eval::operand_iter(operation){
     bytes=bytes.checked_add(machine.register_bytes(reg)?).ok_or(Error::MemoryExceeded)?;
    }
   }
  }else{
   // A block entry executes a parallel Phi group; including every available
   // register conservatively bounds its possible aggregate copies.
   bytes=machine.live_register_bytes()?;
  }
  let scalar=|reg:nested::Reg|->Result<usize,Error>{match machine.registers.get(reg.0).and_then(Option::as_ref){
   Some(Value::U64(value))=>usize::try_from(*value).map_err(|_|Error::MemoryExceeded),
   Some(Value::I64(value))=>usize::try_from(*value).map_err(|_|Error::MemoryExceeded),
   _=>Err(Error::Plan("sequence capacity needs an integer".into())),
  }};
  let growth=match operation{
   Some(nested::Op::VecNew{capacity,..})=>scalar(*capacity)?.checked_mul(std::mem::size_of::<Value>()).ok_or(Error::MemoryExceeded)?,
   Some(nested::Op::VecReserve{source,additional,..})=>{
    let Some(Value::Vector{elements,capacity})=machine.registers.get(source.0).and_then(Option::as_ref) else{return Err(Error::Plan("Vec reserve source missing".into()));};
    elements.len().checked_add(scalar(*additional)?).map(|needed|needed.max(capacity.saturating_mul(2)))
     .and_then(|capacity|capacity.checked_mul(std::mem::size_of::<Value>())).ok_or(Error::MemoryExceeded)?
   },
   Some(nested::Op::Call{name,..}|nested::Op::CallUnit{name,..})=>{
    if celc_async_mir::owned::is_direct_send(name){0}
    else if let Some(storage)=machine.helper_storage(){
     if self.parents.len()+machine.call_depth()>=self.options.max_depth{return Err(Error::DepthExceeded);}
     storage
    }else if celc_mir::codecs::is_builtin(name)||crate::nif::parse_nif_callee(name).is_some(){
     let expanded=if name=="std::term::decode_tokens"{celc_mir::codecs::expanded_token_scratch(bytes)}else{0};
     bytes.checked_mul(40).and_then(|size|size.checked_add(expanded+1024)).ok_or(Error::MemoryExceeded)?
    }else{0}
   },
   _=>0,
  };
  let memory=machine.managed_memory_bytes()?.checked_add(self.ancestor_bytes()?).and_then(|total|total.checked_add(bytes.checked_mul(4)?))
   .and_then(|bytes|bytes.checked_add(growth)).ok_or(Error::MemoryExceeded)?;
  Ok((1+(bytes as u64)/64,memory))
 }
 /// The cooperative JIT yields before the next chargeable site when the slice
 /// is spent. A bulk primitive may finish in one piece and use more than the
 /// remaining slice credit. The request's total fuel limit still applies.
 pub fn poll(&mut self,budget:u32)->Poll{
  self.poll_with_send(budget,None)
 }
 pub(crate) fn poll_with_send(&mut self,budget:u32,send_host:Option<&dyn DirectSendHost>)->Poll{
  self.poll_with_sync_await(budget,send_host,None)
 }
 pub(crate) fn poll_with_sync_await(
  &mut self,
  budget:u32,
  send_host:Option<&dyn DirectSendHost>,
  mut sync_await:Option<&mut dyn SyncAwaitHost>,
 )->Poll{
  if let Some(error)=self.terminal_error.take(){return Poll::Failed(error);}
  if self.finished{return Poll::Failed(Error::AlreadyFinished);}
  if let Err(error)=self.check_control(){return self.fail(error);}
  self.deadline_check_countdown=63;
  if let Some(ticket)=self.fast_proc_wait{return Poll::Awaiting(ticket);}
  if let Some((ticket,_))=self.fast_stackless_wait{return Poll::Awaiting(ticket);}
  if let Some(waiting)=&self.waiting{return Poll::Awaiting(waiting.ticket);}
  if budget==0{return Poll::Yielded;}
  #[cfg(test)] let fused_allowed=!self.generic_jit_only;
  #[cfg(not(test))] let fused_allowed=true;
  if fused_allowed&&(self.local_loop.is_some()||self.executable.as_ref().is_some_and(|e|e.local_loop.is_some())){
   if let Some(p)=local_send::poll(self,budget,send_host){return p}
  }
  let map_jit_err=|err:crate::eval::Error|->Error{
   match err{
    crate::eval::Error::DepthExceeded=>Error::DepthExceeded,
    crate::eval::Error::MemoryExceeded=>Error::MemoryExceeded,
    crate::eval::Error::OutputExceeded=>Error::OutputExceeded,
    crate::eval::Error::Cancelled=>Error::Cancelled,
    crate::eval::Error::DeadlineExceeded=>Error::DeadlineExceeded,
    crate::eval::Error::ShutdownTimeout=>Error::DeadlineExceeded,
    crate::eval::Error::Runtime(fault)=>Error::Machine(fault),
    crate::eval::Error::InvalidValue(m)=>Error::Machine(Fault::InvalidValue(m)),
    crate::eval::Error::InvalidPlan(m)=>Error::Plan(m),
   }
  };
  let poll_budget=budget;
  let mut quantum=poll_budget;
  loop{
   if let Some(mut active)=self.native_fiber.take(){
    let step_quantum=u64::from(quantum);
    let max_output_bytes=self.options.available_output(self.output_used);
    let host_arg=if active.kind==HelperKind::Pure{None}else{send_host};
    let io_reply=std::mem::take(&mut active.pending_io_reply);
    match active.session.poll(step_quantum,max_output_bytes,host_arg,self.options.cancel.as_ref(),self.options.deadline,io_reply){
     crate::cranelift_jit::fiber::FiberPoll::Yielded{fuel_consumed,output}=>{
      if let Err(err)=self.merge_jit_output(&output){return self.fail(err);}
      if let Err(err)=self.charge(fuel_consumed){return self.fail(err);}
      self.stats.steps=self.stats.steps.saturating_add(fuel_consumed);
      self.stats.backend="cranelift-jit";
      self.stats.jit_frames="native-stack";
      self.native_fiber=Some(active);
      return Poll::Yielded;
     }
     crate::cranelift_jit::fiber::FiberPoll::AwaitingDirectTcp{ticket,is_read,fuel_consumed,output}=>{
      if let Err(err)=self.merge_jit_output(&output){return self.fail(err);}
      if let Err(err)=self.charge(fuel_consumed){return self.fail(err);}
      self.stats.steps=self.stats.steps.saturating_add(fuel_consumed);
      self.stats.backend="cranelift-jit";
      self.stats.jit_frames="native-stack";
      self.ordinal=ticket.ordinal;
      self.waiting=Some(Waiting{
       ticket,carry:Vec::new(),result:None,bind_result:false,next:self.segment,
       inline_dest:None,inline_unit:false,table_point:false,retry_after_load:false,
       fast_tcp_read:is_read,fast_tcp_write:!is_read,inline_callee:None,
      });
      self.native_fiber=Some(active);
      return Poll::Awaiting(ticket);
     }
     crate::cranelift_jit::fiber::FiberPoll::AwaitingProc{ticket,result_shape,request,fuel_consumed,output}=>{
      if !output.is_empty(){
       if let Err(err)=self.merge_jit_output(&output){return self.fail(err);}
      }
      if let Err(err)=self.charge(fuel_consumed){return self.fail(err);}
      self.stats.steps=self.stats.steps.saturating_add(fuel_consumed);
      self.stats.backend="cranelift-jit";
      self.stats.jit_frames="native-stack";
      self.ordinal=ticket.ordinal;
      if result_shape.is_none() && request.is_none() {
       self.fast_proc_wait=Some(ticket);
       self.native_fiber=Some(active);
       return Poll::Awaiting(ticket);
      }
      let inline_callee=request.as_ref().map(|(c,_)|c.clone());
      if let Some((callee,arguments))=request{
       self.request=Some(AwaitRequest{ticket,callee,arguments,result_shape:result_shape.clone()});
      }
      self.waiting=Some(Waiting{
       ticket,carry:Vec::new(),result:result_shape,bind_result:false,next:self.segment,
       inline_dest:None,inline_unit:false,table_point:false,retry_after_load:false,
       fast_tcp_read:false,fast_tcp_write:false,inline_callee,
      });
      self.native_fiber=Some(active);
      return Poll::Awaiting(ticket);
     }
     crate::cranelift_jit::fiber::FiberPoll::AwaitingFallback{ticket,callee,args,result_shape,partial_write,fuel_consumed,output}=>{
      if let Err(err)=self.merge_jit_output(&output){return self.fail(err);}
      if let Err(err)=self.charge(fuel_consumed){return self.fail(err);}
      self.stats.steps=self.stats.steps.saturating_add(fuel_consumed);
      self.stats.backend="cranelift-jit";
      self.stats.jit_frames="native-stack";
      self.ordinal=ticket.ordinal;
      if let Some(partial)=partial_write{self.pending_partial_write=Some(partial);}
      self.request=Some(AwaitRequest{ticket,callee:callee.to_owned(),arguments:args,result_shape:Some(Arc::clone(&result_shape))});
      self.waiting=Some(Waiting{
       ticket,carry:Vec::new(),result:Some(result_shape),bind_result:false,next:self.segment,
       inline_dest:None,inline_unit:false,table_point:false,retry_after_load:false,
       fast_tcp_read:false,fast_tcp_write:false,inline_callee:Some(callee.to_owned()),
      });
      self.native_fiber=Some(active);
      return Poll::Awaiting(ticket);
     }
     crate::cranelift_jit::fiber::FiberPoll::Complete{outcome,remaining_fuel}=>{
      match outcome.error{
       None=>{
        if let Err(err)=self.merge_jit_output(&outcome.output){return self.fail(err);}
        if let Err(err)=self.charge(remaining_fuel){return self.fail(err);}
        self.stats.steps=self.stats.steps.saturating_add(remaining_fuel);
        self.stats.max_depth=self.stats.max_depth.max(active.base_depth.saturating_add(outcome.stats.max_depth));
        self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(active.base_mem.saturating_add(outcome.stats.peak_memory_bytes));
        self.stats.backend="cranelift-jit";
        self.stats.jit_frames="native-stack";
        match active.helper_dest{
         None=>{
          let before=self.stats.fuel_used;
          match self.complete_segment_with_sync(outcome.reply,send_host,match sync_await { Some(ref mut h) => Some(&mut **h), None => None }){
           Ok(Poll::Yielded)=>{
            let consumed=self.stats.fuel_used.saturating_sub(before).saturating_add(remaining_fuel).clamp(1,u64::from(u32::MAX));
            quantum=quantum.saturating_sub(consumed as u32);
            if quantum!=0{continue;}
            return Poll::Yielded;
           }
           Ok(poll)=>return poll,
           Err(error)=>match self.fail_or_unwind(error){Some(p)=>return p,None=>continue},
          }
         }
         Some(dest)=>{
          let Some(machine)=self.machine.as_mut() else{return self.fail(Error::Plan("missing active Owned async segment".into()));};
          match (dest,outcome.reply){
           (Some(reg),Some(val))=>{if let Err(f)=machine.store(reg,val){return self.fail(Error::Machine(f));}}
           (None,None)=>{}
           _=>return self.fail(Error::Plan("JIT helper return mismatch".into())),
          }
          machine.cursor.next_op+=1;
          let consumed=remaining_fuel.clamp(1,u64::from(u32::MAX)) as u32;
          quantum=quantum.saturating_sub(consumed);
          if quantum!=0{continue;}
          return Poll::Yielded;
         }
        }
       }
       Some(err)=>{
        let _=self.merge_jit_output(&outcome.output);
        if matches!(err,crate::eval::Error::OutputExceeded){
         self.options.fail_output_exceeded();
        }
        let _=self.charge(remaining_fuel);
        let mapped=map_jit_err(err);
        if active.helper_dest.is_some(){
         if let Some(res)=self.try_catch_machine_error(&mapped,true){
          match res{Ok(())=>continue,Err(e)=>return self.fail(e),}
         }
         if let Some(res)=self.try_catch_dynamic_error(&mapped){
          match res{Ok(())=>continue,Err(e)=>return self.fail(e),}
         }
        }
        match self.fail_or_unwind(mapped){Some(p)=>return p,None=>continue}
       }
      }
     }
    }
   }
   #[cfg(test)]
   let allow_native_seg=!self.strict_audit && !self.trace_terminal && !self.generic_jit_only;
   #[cfg(not(test))]
   let allow_native_seg=!self.strict_audit && !self.trace_terminal;
   if allow_native_seg {
    let at_entry=self.machine.as_ref().is_some_and(|m|
     m.cursor.block==0 && m.cursor.next_op==0 && !m.cursor.entered && m.call_depth()==1
    );
    let tiny_glue=self.keep_machine_across_await
     && matches!(self.plan.segments()[self.segment].exit,SegmentExit::Await{..})
     && self.plan.helpers().is_empty()
     && {
      let seg_fn=&self.plan.segments()[self.segment].function;
      seg_fn.blocks.len()<=2 && seg_fn.blocks.iter().map(|b|b.operations.len()).sum::<usize>()<16
     };
    if at_entry && !tiny_glue {
     if quantum>=64 {
     let seg_jit=self.executable.as_ref()
      .and_then(|exe|exe.helper_jits.get(self.plan.name()))
      .cloned();
      if let Some((meta,compiled_arc))=seg_jit.as_deref().and_then(|hj|hj.compiled_segment_arc(self.segment)) {
      let compiled=&*compiled_arc;
      let seg_kind=meta.kind;
      let send_ok=!meta.has_direct_send
       ||(meta.touches_heap&&self.options.shared.is_none()&&self.options.shared_output.is_none()&&self.parents.is_empty()&&self.output_used==0);
      let kind_ok=send_ok&&match seg_kind{
       HelperKind::Pure=>true,
       HelperKind::ClockOnly=>send_host.is_some(),
       HelperKind::TablePointReadOnly=>send_host.is_some(),
       HelperKind::TablePointBounded=>send_host.is_some(),
       HelperKind::TablePoint=>send_host.is_some(),
       HelperKind::DirectTcpIo=>!meta.acyclic&&send_host.is_some()&&!self.options.shared.as_ref().is_some_and(|b|b.is_control()),
       HelperKind::DirectProcIo=>send_host.is_some()&&!self.options.shared.as_ref().is_some_and(|b|b.is_control()),
       HelperKind::Ineligible=>false,
      };
      if kind_ok {
       if let Err(err)=self.check_control(){return self.fail(err);}
       let machine=self.machine.as_ref().unwrap();
       let param_count=self.plan.segments()[self.segment].function.parameters.len();
       let mut skip_acyclic_marshal=false;
       if meta.acyclic&&param_count>0{
        let mut param_bytes=0usize;
        for i in 0..param_count{
         if let Ok(b)=machine.register_bytes(nested::Reg(i)){
          param_bytes=param_bytes.saturating_add(b);
          if param_bytes>2048{skip_acyclic_marshal=true;break;}
         }
        }
       }
       let base_depth=self.parents.len();
       let max_mem=self.options.max_memory_bytes;
       let base_mem=self.ancestor_bytes().ok();
       if let (Some(avail_depth),Some(base_mem))=(
        self.options.max_depth.checked_sub(base_depth).filter(|&d|d>0),
        base_mem,
       ) {
        if !skip_acyclic_marshal&&max_mem.checked_sub(base_mem).is_some_and(|m|m>0) {
         let avail_mem=max_mem-base_mem;
         let mut params=Vec::with_capacity(param_count);
         let mut params_ok=true;
         for i in 0..param_count{
          match machine.read(nested::Reg(i)){
           Ok(v)=>params.push(v),
           Err(_)=>{params_ok=false;break;}
          }
         }
         if params_ok {
          let side_effectful=matches!(seg_kind,HelperKind::TablePoint|HelperKind::TablePointBounded|HelperKind::DirectTcpIo|HelperKind::DirectProcIo);
          let non_replayable=meta.has_print || side_effectful;
          let jit_opts=crate::eval::Options{
           max_depth:avail_depth,
           max_memory_bytes:avail_mem,
           max_output_bytes:self.options.available_output(self.output_used),
           cancel:self.options.cancel.clone(),
           deadline:self.options.deadline,
          };
          let seg_name=self.plan.segments()[self.segment].function.name.as_str();
          let use_fiber=matches!(seg_kind,HelperKind::DirectTcpIo|HelperKind::DirectProcIo)||(!meta.acyclic && seg_kind!=HelperKind::TablePointBounded);
          if use_fiber {
           let started=if seg_kind==HelperKind::DirectProcIo{
            if self.invocation==0{
             match fresh_invocation(){
              Ok(inv)=>self.invocation=inv,
              Err(err)=>return self.fail(err),
             }
            }
            let entry_fn_arc=self.prepared_segments.as_ref()
             .and_then(|s|s.get(self.segment))
             .map(|p|Arc::clone(p.entry_function()))
             .unwrap_or_else(||Arc::new(self.plan.segments()[self.segment].function.clone()));
            crate::cranelift_jit::fiber::NativeFiberSession::start_proc_io(
             Arc::clone(&compiled_arc),entry_fn_arc,params,jit_opts,
             (self.invocation,self.ordinal,self.code.version,self.code.release_id),0,
            ).ok()
           }else if seg_kind==HelperKind::DirectTcpIo{
            if self.invocation==0{
             match fresh_invocation(){
              Ok(inv)=>self.invocation=inv,
              Err(err)=>return self.fail(err),
             }
            }
            crate::cranelift_jit::fiber::NativeFiberSession::start_io(
             Arc::clone(&compiled_arc),seg_name.to_owned(),params,jit_opts,
             (self.invocation,self.ordinal,self.code.version,self.code.release_id),
            ).ok().flatten()
           }else{
            crate::cranelift_jit::fiber::NativeFiberSession::start(
             Arc::clone(&compiled_arc),seg_name.to_owned(),params,jit_opts,false,
            ).ok()
           };
           if let Some(session)=started{
            if seg_kind==HelperKind::DirectProcIo
             && self.parents.is_empty()
             && self.plan.segments().len()==1
             && matches!(self.plan.segments()[0].exit,SegmentExit::Complete)
            {
             self.recycle_machine();
             if let Some(bufs)=self.spare_buffers.take(){bufs.recycle();}
            }
            self.native_fiber=Some(Box::new(ActiveNativeFiber{
             session,kind:seg_kind,base_depth,base_mem,helper_dest:None,pending_io_reply:crate::cranelift_jit::fiber::FiberIoReply::None,
            }));
            continue;
           }
           // Fall through to resumable_jit if I/O fiber cap is reached or stack reservation fails.
          }else{
          let quantum_limit=(!side_effectful).then_some(u64::from(quantum));
          let outcome=compiled.run_with_host(
           seg_name,&params,&jit_opts,if seg_kind==HelperKind::Pure{None}else{send_host},false,quantum_limit,
           ||crate::eval::Outcome{
            reply:None,output:Vec::new(),stats:crate::eval::Stats::default(),
            error:Some(crate::eval::Error::InvalidPlan("stackless fallback".into())),
           },
          );
          if let Some(outcome)=outcome {
           match outcome.error {
            None => {
             if let Err(err)=self.merge_jit_output(&outcome.output){return self.fail(err);}
             let fuel_used=outcome.stats.fuel_used;
             if let Err(err)=self.charge(fuel_used){return self.fail(err);}
             self.stats.steps=self.stats.steps.saturating_add(fuel_used);
             self.stats.max_depth=self.stats.max_depth.max(base_depth.saturating_add(outcome.stats.max_depth));
             self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(base_mem.saturating_add(outcome.stats.peak_memory_bytes));
             self.stats.backend="cranelift-jit";
             self.stats.jit_frames="native-stack";
             let before=self.stats.fuel_used;
             match self.complete_segment_with_sync(outcome.reply,send_host,match sync_await { Some(ref mut h) => Some(&mut **h), None => None }){
              Ok(Poll::Yielded)=>{
               let consumed=self.stats.fuel_used.saturating_sub(before).saturating_add(fuel_used).clamp(1,u64::from(u32::MAX));
               quantum=quantum.saturating_sub(consumed as u32);
               if quantum!=0{continue;}
               return Poll::Yielded;
              }
              Ok(poll)=>return poll,
              Err(error)=>match self.fail_or_unwind(error){Some(p)=>return p,None=>continue},
             }
            }
            Some(err) if non_replayable => {
             let _=self.merge_jit_output(&outcome.output);
             if matches!(err,crate::eval::Error::OutputExceeded){
              self.options.fail_output_exceeded();
             }
             let fuel_used=outcome.stats.fuel_used;
             let _=self.charge(fuel_used);
             let mapped=match err{
              crate::eval::Error::DepthExceeded=>Error::DepthExceeded,
              crate::eval::Error::MemoryExceeded=>Error::MemoryExceeded,
              crate::eval::Error::OutputExceeded=>Error::OutputExceeded,
              crate::eval::Error::Cancelled=>Error::Cancelled,
              crate::eval::Error::DeadlineExceeded=>Error::DeadlineExceeded,
              crate::eval::Error::ShutdownTimeout=>Error::DeadlineExceeded,
              crate::eval::Error::Runtime(fault)=>Error::Machine(fault),
              crate::eval::Error::InvalidValue(m)=>Error::Machine(Fault::InvalidValue(m)),
              crate::eval::Error::InvalidPlan(m)=>Error::Plan(m),
             };
             match self.fail_or_unwind(mapped){Some(p)=>return p,None=>continue}
            }
            Some(_) => {}
           }
          }
          }
         }
        }
       }
      }
     }
     }else if quantum<1024 && quantum<poll_budget {
      return Poll::Yielded;
     }
    }
   }
   let Some(machine)=self.machine.as_mut() else{return self.fail(Error::Plan("missing active Owned async segment".into()));};
   let pin=match machine.take_jit_body(){Ok(pin)=>pin,Err(error)=>return self.fail(Error::Machine(error))};
   let body=&pin.1;
   self.stats.backend="cranelift-jit";
   self.stats.jit_frames="resumable";
   let kernel=body.scalar.as_ref();
   #[cfg(test)] let kernel=kernel.filter(|_|!self.generic_jit_only);
   let mut scalar_progressed=false;
   if let Some(kernel)=kernel{
    let q_before=quantum;
    let ancestors=match self.ancestor_bytes(){Ok(bytes)=>bytes,Err(error)=>return self.fail(error)};
    let machine=self.machine.as_mut().unwrap();
    if let Err(error)=kernel.run(machine,&mut self.options,send_host,ancestors,self.parents.len(),&mut quantum,&mut self.stats){
     if let Some(res)=self.try_catch_machine_error(&error,false){match res{Ok(())=>{self.machine.as_mut().unwrap().keep_jit_body(pin);continue;},Err(e)=>match self.fail_or_unwind(e){Some(p)=>return p,None=>continue},}}
     if let Some(res)=self.try_catch_dynamic_error(&error){match res{Ok(())=>{self.machine.as_mut().unwrap().keep_jit_body(pin);continue;},Err(e)=>match self.fail_or_unwind(e){Some(p)=>return p,None=>continue},}}
     match self.fail_or_unwind(error){Some(p)=>return p,None=>continue}
    }
    scalar_progressed=quantum<q_before;
    if quantum==0&&body.yields_at(machine.cursor){machine.keep_jit_body(pin);return Poll::Yielded;}
    if quantum != 0 && kernel.needs_checkpoint(machine.cursor) {
     let mut host=FrameHost{frame:self,error:None,send_host,poll_budget};
     match kernel.try_checkpoint(&mut host,&mut quantum) {
      Ok(true)=>{host.frame.machine.as_mut().unwrap().keep_jit_body(pin);continue;}
      Ok(false)=>(),
      Err(fault)=>{
       let from_host=host.error.is_some();
       let error=host.error.unwrap_or(Error::Machine(fault));
       if let Some(res)=self.try_catch_machine_error(&error,from_host){match res{Ok(())=>{self.machine.as_mut().unwrap().keep_jit_body(pin);continue;},Err(e)=>match self.fail_or_unwind(e){Some(p)=>return p,None=>continue},}}
       if let Some(res)=self.try_catch_dynamic_error(&error){match res{Ok(())=>{self.machine.as_mut().unwrap().keep_jit_body(pin);continue;},Err(e)=>match self.fail_or_unwind(e){Some(p)=>return p,None=>continue},}}
       match self.fail_or_unwind(error){Some(p)=>return p,None=>continue}
      }
     }
    }
   }
   let mut host=FrameHost{frame:self,error:None,send_host,poll_budget};
   // Backend dispatch is not guest work. Pass the actual remaining slice
   // through both engines; a native handoff may return with credit left.
   // For C1M process loops (`has_proc_points`), do not arm per-instruction
   // `scalar_handoff` single-stepping when `kernel.run` made no progress.
   let result=if kernel.is_some() && (!body.has_proc_points || scalar_progressed){
    body.run_scalar_fallback(&mut host,&mut quantum)
   }else{body.run(&mut host,&mut quantum)};
   if let Some(machine)=&mut host.frame.machine{machine.keep_jit_body(pin);}
   match result{
    Ok(crate::resumable_jit::Stop::Switched|crate::resumable_jit::Stop::Yielded) if quantum!=0=>continue,
    Ok(crate::resumable_jit::Stop::Switched|crate::resumable_jit::Stop::Yielded)=>return Poll::Yielded,
    Ok(crate::resumable_jit::Stop::Await)=>return Poll::Awaiting(self.fast_stackless_wait.map(|(t,_)|t).or_else(||self.waiting.as_ref().map(|w|w.ticket)).expect("inline await ticket")),
    Ok(crate::resumable_jit::Stop::Complete(completed))=>{
     if !completed.state.is_empty(){return self.fail(Error::Plan("Actor capture in ordinary async segment".into()));}
     let before=self.stats.fuel_used;
     match self.complete_segment_with_sync(completed.reply,send_host,match sync_await { Some(ref mut h) => Some(&mut **h), None => None }){
      Ok(Poll::Yielded)=>{
       let consumed=self.stats.fuel_used.saturating_sub(before).clamp(1,u64::from(u32::MAX));
       quantum=quantum.saturating_sub(consumed as u32);
       if quantum!=0{continue;}
       return Poll::Yielded;
      }
      Ok(poll)=>return poll,
      Err(error)=>match self.fail_or_unwind(error){Some(p)=>return p,None=>continue},
     }
    }
    Err(error)=>{
     let from_host=host.error.is_some();
     let error=host.error.unwrap_or(Error::Machine(error));
     if let Some(res)=self.try_catch_machine_error(&error,from_host){match res{Ok(())=>continue,Err(e)=>match self.fail_or_unwind(e){Some(p)=>return p,None=>continue},}}
     if let Some(res)=self.try_catch_dynamic_error(&error){match res{Ok(())=>continue,Err(e)=>match self.fail_or_unwind(e){Some(p)=>return p,None=>continue},}}
     match self.fail_or_unwind(error){Some(p)=>return p,None=>continue}
    }
   }
  }
 }
 fn complete_segment(&mut self,reply:Option<Value>,host:Option<&dyn DirectSendHost>)->Result<Poll,Error>{
  self.complete_segment_with_sync(reply,host,None)
 }
 fn complete_segment_with_sync(
  &mut self,
  reply:Option<Value>,
  host:Option<&dyn DirectSendHost>,
  sync_await:Option<&mut dyn SyncAwaitHost>,
 )->Result<Poll,Error>{
  self.check_control()?;
  let table_host=host.filter(|_|self.executable.is_some() && matches!(
   &self.plan.segments()[self.segment].exit, SegmentExit::Await{callee,..}
    if celc_async_mir::owned::table_point(callee).is_some()
  ));
  // The boundary record owns its live operands. Release the previous frame’s
  // values before the registry can allocate the reply, as in ticketed execution.
  if table_host.is_some(){self.retire_segment_values();}
  match &self.plan.segments()[self.segment].exit{
   SegmentExit::Match{targets}=>{
    let Some(Value::Variant{tag,payload:Some(payload)})=reply else{return Err(Error::Plan("async match did not return a tagged packet".into()))};
    let next=*targets.get(tag as usize).ok_or_else(||Error::Plan("async match tag out of range".into()))?;
    let Value::Record(mut values)=*payload else{return Err(Error::Plan("async match payload is not a record".into()))};
    if self.plan.segments()[next].function.signature.parameters.is_empty(){values.clear();}
    self.load_segment(next,values)?;Ok(Poll::Yielded)
   },
   SegmentExit::Complete=>{
    if self.executable.is_none(){
     match (self.plan.result(),reply.as_ref()){
      (None,None)=>{},(Some(shape),Some(value))=>shape.validate_value(value).map_err(|e|Error::ReplyType(e.0))?,
      _=>return Err(Error::ReplyType("Owned async return presence mismatch".into())),
     }
    }
    self.check_control()?;
    if self.parents.is_empty(){
     self.finished=true;
     if !self.reusable{self.clear();}
     Ok(Poll::Complete(reply))
    }else{self.return_async(reply)?;Ok(Poll::Yielded)}
   }
   SegmentExit::Await{callee,arguments,result,carry,bind_result,next,normal_slots,..}=>{
    let Some(Value::Record(mut values))=reply else{return Err(Error::Plan("Owned async boundary did not return a record".into()));};
    let expected=arguments.len()+carry.len();
    if values.len()!=expected.max(1){return Err(Error::Plan("Owned async boundary field count mismatch".into()));}
    if self.options.max_memory_bytes!=usize::MAX || !self.keep_machine_across_await {
     values_budget(values.iter())?;
    }
    values.truncate(expected); // A zero-field boundary carries a synthetic unit.
    let argc=arguments.len();
    if self.executable.is_none(){
     for (value,shape) in values.iter().zip(arguments.iter().chain(carry)){shape.validate_value(value).map_err(|e|Error::ReplyType(e.0))?;}
    }
    self.check_control()?;
    let target=self.program.as_ref().and_then(|program|program.functions().get(callee)).cloned();
    if target.is_none() {
     if let Some(cb)=sync_await {
      if let Some(sync_reply)=cb.try_sync_await(callee,&mut values[..argc]) {
       values.drain(..argc);
       if let Some(slots)=normal_slots{
        let mut projected=Vec::with_capacity(slots.len()+usize::from(*bind_result));
        let mut it=slots.iter().copied().peekable();
        for (idx,val) in values.into_iter().enumerate(){
         if it.peek()==Some(&idx){projected.push(val);it.next();}
        }
        values=projected;
       }
       if *bind_result {
        values.push(sync_reply.expect("bound sync await reply"));
       }
       let next_seg=*next;
       self.charge(1)?;
       if let (Some(prepared),Some(machine))=(self.prepared_segments.as_ref().and_then(|s|s.get(next_seg)),self.machine.as_mut()) {
        machine.for_jit().switch_prepared_segment(prepared,values)?;
        self.segment=next_seg;
        return Ok(Poll::Yielded);
       }
       let buffers=self.spare_buffers.take().unwrap_or_default();
       let machine=make_machine(Arc::clone(&self.code),&self.plan,next_seg,values,self.executable.as_deref(),buffers)?;
       self.machine=Some(machine.into());
       self.segment=next_seg;
       return Ok(Poll::Yielded);
      }
     }
    }
    if self.invocation==0{self.invocation=fresh_invocation()?;}
    self.ordinal=self.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
    let ticket=AwaitTicket{invocation:self.invocation,ordinal:self.ordinal,version:self.code.version,release:self.code.release_id};
    if let Some(host)=table_host{
     if let Some(reply)=host.table_point(callee,&mut values[..argc],result.as_deref())?{
      values.drain(..argc);
      self.waiting=Some(Waiting{ticket,carry:values,result:result.clone(),bind_result:*bind_result,next:*next,inline_dest:None,inline_unit:false,table_point:false,retry_after_load:false,fast_tcp_read:false,fast_tcp_write:false,inline_callee:None});
      self.resume_inner(ticket,Some(reply),true)?;
      return Ok(Poll::Yielded);
     }
    }
    let mut values=values.into_iter();
    let args=values.by_ref().take(argc).collect();
    let carried=values.collect();
    self.request=Some(AwaitRequest{ticket,callee:callee.clone(),arguments:args,result_shape:result.clone()});
    self.waiting=Some(Waiting{ticket,carry:carried,result:result.clone(),bind_result:*bind_result,next:*next,inline_dest:None,inline_unit:false,table_point:false,retry_after_load:false,fast_tcp_read:false,fast_tcp_write:false,inline_callee:None});
    if self.keep_machine_across_await && target.is_none() {
     self.retire_segment_values();
    } else {
     self.recycle_machine();
    }
    if let Some(target)=target{self.enter_async(target)?;Ok(Poll::Yielded)}else{Ok(Poll::Awaiting(ticket))}
   }
   SegmentExit::Jump{next,carry}=>{
    let next=*next;let count=carry.len();
    let Some(Value::Record(mut values))=reply else{return Err(Error::Plan("async jump boundary did not return a record".into()));};
    if values.len()!=count.max(1){return Err(Error::Plan("async jump carrier count mismatch".into()));}
    if count==0{values.clear();}
    self.load_segment(next,values)?;Ok(Poll::Yielded)
   }
   SegmentExit::Branch{yes,no,carry}=>{
    let Some(Value::Record(mut values))=reply else{return Err(Error::Plan("async branch boundary did not return a record".into()));};
    if values.len()!=carry.len()+1{return Err(Error::Plan("async branch carrier count mismatch".into()));}
    let Value::Bool(condition)=values.remove(0) else{return Err(Error::Plan("async branch condition is not bool".into()));};
    let edge=if condition{yes.clone()}else{no.clone()};
    // Retire old registers before allocating the projected next-frame inputs.
    self.retire_segment_values();
    let mut bytes=self.ancestor_bytes()?;
    for value in &values{bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?).ok_or(Error::MemoryExceeded)?;}
    bytes=bytes.checked_add(values.capacity().saturating_sub(values.len())*std::mem::size_of::<Value>()).ok_or(Error::MemoryExceeded)?;
    let storage=edge.slots.len().checked_mul(std::mem::size_of::<Value>()).ok_or(Error::MemoryExceeded)?;
    if bytes.checked_add(storage).is_none_or(|total|total>self.options.max_memory_bytes){return Err(Error::MemoryExceeded);}
    self.charge(values.len() as u64+1)?;
    let mut inputs=Vec::new();inputs.try_reserve_exact(edge.slots.len()).map_err(|_|Error::MemoryExceeded)?;
    let memory=bytes.checked_add(inputs.capacity()*std::mem::size_of::<Value>()).ok_or(Error::MemoryExceeded)?;
    if memory>self.options.max_memory_bytes{return Err(Error::MemoryExceeded);}
    self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(memory);
    let mut slots=edge.slots.iter().copied().peekable();
    for (index,value) in values.into_iter().enumerate(){if slots.peek()==Some(&index){inputs.push(value);slots.next();}}
    if slots.next().is_some(){return Err(Error::Plan("async branch projection out of range".into()));}
    self.load_segment(edge.target,inputs)?;Ok(Poll::Yielded)
   }
  }
 }
 // Discard the previous segment’s live values before installing the continuation.
 fn retire_segment_values(&mut self){
  if let Some(machine)=self.machine.as_mut().filter(|m|{
   m.registers.capacity()*std::mem::size_of::<Option<Value>>()
    +m.memory.as_ref().map_or(0,|mem|mem.costs.capacity()*std::mem::size_of::<usize>())<=crate::REGISTER_POOL_ITEM_BYTES
  }){
   machine.for_jit().clear_values();
  }else{self.recycle_machine();}
 }
 fn load_segment(&mut self,next:usize,parameters:Vec<Value>)->Result<(),Error>{
  let segment=self.plan.segments().get(next).ok_or_else(||Error::Plan("async control target out of range".into()))?;
  let storage=segment.function.kinds.len().checked_mul(std::mem::size_of::<Option<Value>>()+std::mem::size_of::<usize>()).ok_or(Error::MemoryExceeded)?;
  let mut bytes=0usize;
  for value in &parameters{bytes=bytes.checked_add(crate::eval::logical_value_bytes(value)?).ok_or(Error::MemoryExceeded)?;}
  let memory=bytes.checked_mul(2).and_then(|bytes|bytes.checked_add(storage))
   .and_then(|bytes|bytes.checked_add(self.ancestor_bytes().ok()?)).ok_or(Error::MemoryExceeded)?;
  if memory>self.options.max_memory_bytes{return Err(Error::MemoryExceeded);}
  self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(memory);
  self.charge(1+(bytes as u64)/64)?;
  if let (Some(prepared),Some(machine))=(self.prepared_segments.as_ref().and_then(|s|s.get(next)),self.machine.as_mut()){
   machine.for_jit().switch_prepared_segment(prepared,parameters)?;
   self.check_control()?;self.segment=next;return Ok(());
  }
  self.recycle_machine();
  let buffers=self.spare_buffers.take().unwrap_or_default();
  let machine=if let Some(prepared)=self.prepared_segments.as_ref().and_then(|s|s.get(next)){
   Machine::with_prepared_functions_reusing(Arc::clone(&self.code),prepared,parameters,true,buffers).map_err(Error::from)?
  }else{
   make_machine(Arc::clone(&self.code),&self.plan,next,parameters,self.executable.as_deref(),buffers)?
  };
  self.check_control()?;self.machine=Some(machine.into());self.segment=next;Ok(())
 }
 /// Wrong/stale tickets and wrong reply types preserve the wait. A successful
 /// resume consumes it once; another response cannot overwrite a newer await.
 pub fn resume(&mut self,ticket:AwaitTicket,reply:Option<Value>)->Result<(),Error>{
  self.resume_inner(ticket,reply,true)
 }
 pub(crate) fn resume_trusted(&mut self,ticket:AwaitTicket,reply:Option<Value>)->Result<(),Error>{
  if self.finished{return Err(Error::AlreadyFinished);}
  if let Some((wait_ticket,dest))=self.fast_stackless_wait{
   if wait_ticket!=ticket{return Err(Error::StaleTicket);}
   if self.request.is_some(){return Err(Error::RequestNotTaken);}
   if let Err(error)=self.check_control(){self.finished=true;self.clear();return Err(error);}
   self.deadline_check_countdown=63;
   if self.options.max_memory_bytes==usize::MAX{
    if let Err(error)=self.charge(1){self.finished=true;self.clear();return Err(error);}
   }else{
    let bytes=boundary_bytes(reply.iter())?;
    let loading=1+(bytes as u64)/64;
    let machine_bytes=match self.machine.as_ref(){Some(m)=>m.managed_memory_bytes()?,None=>0};
    let ancestor=self.ancestor_bytes()?;
    let memory=bytes.checked_add(machine_bytes).and_then(|m|m.checked_add(ancestor)).ok_or(Error::MemoryExceeded)?;
    if memory>self.options.max_memory_bytes{self.finished=true;self.clear();return Err(Error::MemoryExceeded);}
    self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(memory);
    if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
   }
   self.fast_stackless_wait=None;
   let machine=self.machine.as_mut().ok_or_else(||Error::Plan("inline await machine missing".into()))?.for_jit();
   if let (Some(dest),Some(val))=(dest,reply){
    machine.store(dest,val).map_err(Error::from)?;
   }
   machine.cursor.next_op+=1;
   return Ok(());
  }
  if self.fast_proc_wait.is_some(){
   return self.resume_inner(ticket,reply,false);
  }
  if let Err(error)=self.check_control(){self.finished=true;self.clear();return Err(error);}
  self.deadline_check_countdown=63;
  let waiting=self.waiting.as_ref().ok_or(Error::NotWaiting)?;
  if waiting.ticket!=ticket{return Err(Error::StaleTicket);}
  if self.request.is_some(){return Err(Error::RequestNotTaken);}
  let has_normal_slots=matches!(self.plan.segments().get(self.segment).map(|s|&s.exit),Some(SegmentExit::Await{normal_slots:Some(_),..}));
  if has_normal_slots || self.native_fiber.is_some() || waiting.table_point || waiting.fast_tcp_read || waiting.fast_tcp_write || waiting.retry_after_load || waiting.inline_dest.is_some() || waiting.inline_unit || self.options.max_memory_bytes!=usize::MAX {
   return self.resume_inner(ticket,reply,false);
  }
  self.charge(1)?;
  let mut waiting=self.waiting.take().unwrap();
  if waiting.bind_result{waiting.carry.push(reply.unwrap());}
  let next=waiting.next;
  if let (Some(prepared),Some(machine))=(self.prepared_segments.as_ref().and_then(|s|s.get(next)),self.machine.as_mut()){
   machine.for_jit().switch_prepared_segment(prepared,waiting.carry)?;
   self.segment=next;
   return Ok(());
  }
  let buffers=self.spare_buffers.take().unwrap_or_default();
  let built=if let Some(prepared)=self.prepared_segments.as_ref().and_then(|s|s.get(next)){
   Machine::with_prepared_functions_reusing(Arc::clone(&self.code),prepared,waiting.carry,true,buffers).map_err(Error::from)
  }else{
   make_machine(Arc::clone(&self.code),&self.plan,next,waiting.carry,self.executable.as_deref(),buffers)
  };
  match built{
   Ok(machine)=>{self.machine=Some(machine.into());self.segment=next;Ok(())}
   Err(error)=>{self.finished=true;self.clear();Err(error)}
  }
 }
 /// Zero-box direct-TCP read resume fast path: when an active `NativeFiberSession`
 /// is parked on a `fast_tcp_read`, deliver `SharedBytes` straight into
 /// `FiberIoReply::DirectReadBytes` without `Value::Ok(Box<Value::Bytes>)`
 /// boxing/unboxing or recursive `boundary_bytes` traversal.
 pub fn resume_direct_tcp_bytes(&mut self,ticket:AwaitTicket,bytes:celc_mir::sum_layout::SharedBytes)->Result<(),Error>{
  if self.native_fiber.is_none(){
   return self.resume_inner(ticket,Some(Value::Ok(crate::box_value(Value::Bytes(bytes)))),true);
  }
  if self.finished{return Err(Error::AlreadyFinished);}
  if let Err(error)=self.check_control(){self.finished=true;self.clear();return Err(error);}
  self.deadline_check_countdown=63;
  let waiting=self.waiting.as_ref().ok_or(Error::NotWaiting)?;
  if waiting.ticket!=ticket{return Err(Error::StaleTicket);}
  if self.request.is_some(){return Err(Error::RequestNotTaken);}
  if !waiting.fast_tcp_read{
   return self.resume_inner(ticket,Some(Value::Ok(crate::box_value(Value::Bytes(bytes)))),true);
  }
  let logical_bytes=(2*std::mem::size_of::<Value>()).saturating_add(bytes.capacity());
  let loading=1+(logical_bytes as u64)/64;
  if logical_bytes>self.options.max_memory_bytes{
   self.finished=true;self.clear();return Err(Error::MemoryExceeded);
  }
  self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(logical_bytes);
  if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
  self.waiting=None;
  self.native_fiber.as_mut().unwrap().pending_io_reply=crate::cranelift_jit::fiber::FiberIoReply::DirectReadBytes(bytes);
  Ok(())
 }
 pub(crate) fn resume_direct_io_reply(&mut self,ticket:AwaitTicket,reply:crate::cranelift_jit::fiber::FiberIoReply)->Result<(),Error>{
  if self.native_fiber.is_none(){
   return self.resume_inner(ticket,reply.into_fallback_value(),true);
  }
  if self.finished{return Err(Error::AlreadyFinished);}
  if let Err(error)=self.check_control(){self.finished=true;self.clear();return Err(error);}
  self.deadline_check_countdown=63;
  if self.fast_proc_wait==Some(ticket){
   let logical_bytes=reply.logical_boundary_bytes()?;
   let loading=1+(logical_bytes as u64)/64;
   if logical_bytes>self.options.max_memory_bytes{
    self.finished=true;self.clear();return Err(Error::MemoryExceeded);
   }
   self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(logical_bytes);
   if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
   self.fast_proc_wait=None;
   self.native_fiber.as_mut().unwrap().pending_io_reply=reply;
   return Ok(());
  }
  let waiting=self.waiting.as_ref().ok_or(Error::NotWaiting)?;
  if waiting.ticket!=ticket{return Err(Error::StaleTicket);}
  if self.request.is_some(){return Err(Error::RequestNotTaken);}
  if waiting.table_point || waiting.retry_after_load{
   return self.resume_inner(ticket,reply.into_fallback_value(),true);
  }
  if waiting.fast_tcp_read && !matches!(reply,crate::cranelift_jit::fiber::FiberIoReply::DirectReadBytes(_)|crate::cranelift_jit::fiber::FiberIoReply::DirectBytesRes(_)){
   return Err(Error::ReplyType("Owned async tcp_read reply mismatch".into()));
  }
  if waiting.fast_tcp_write && !matches!(reply,crate::cranelift_jit::fiber::FiberIoReply::DirectU64(_)){
   return Err(Error::ReplyType("Owned async tcp_write reply mismatch".into()));
  }
  let logical_bytes=reply.logical_boundary_bytes()?;
  let loading=1+(logical_bytes as u64)/64;
  if logical_bytes>self.options.max_memory_bytes{
   self.finished=true;self.clear();return Err(Error::MemoryExceeded);
  }
  self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(logical_bytes);
  if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
  self.waiting=None;
  self.native_fiber.as_mut().unwrap().pending_io_reply=reply;
  Ok(())
 }
 /// Zero-box C1M process wakeup fast path: deliver flattened Cranelift `u64`
 /// ABI slots straight into an active `NativeFiberSession` without allocating
 /// intermediate `Value` / `Box<Value>` wrappers. Returns `false` when the
 /// frame is running on stackless `resumable_jit` so the caller uses `resume_trusted`.
 pub(crate) fn resume_inline_words(&mut self,ticket:AwaitTicket,words:&[u64])->bool{
  if self.finished||self.native_fiber.is_none()||words.len()>8{return false;}
  if self.fast_proc_wait==Some(ticket){
   if self.charge(1).is_err(){return false;}
   self.fast_proc_wait=None;
   let mut buf=[0u64;8];
   buf[..words.len()].copy_from_slice(words);
   self.native_fiber.as_mut().unwrap().pending_io_reply=crate::cranelift_jit::fiber::FiberIoReply::InlineWords{
    len:words.len() as u8,
    words:buf,
   };
   return true;
  }
  let Some(waiting)=self.waiting.as_ref() else{return false;};
  if waiting.ticket!=ticket||self.request.is_some()||waiting.table_point||waiting.fast_tcp_read||waiting.fast_tcp_write{
   return false;
  }
  if self.charge(1).is_err(){return false;}
  self.waiting=None;
  let mut buf=[0u64;8];
  buf[..words.len()].copy_from_slice(words);
  self.native_fiber.as_mut().unwrap().pending_io_reply=crate::cranelift_jit::fiber::FiberIoReply::InlineWords{
   len:words.len() as u8,
   words:buf,
  };
  true
 }
 // Input copies and replies overlap the still-live caller registers. Budget each
 // overlap before publishing the request or writing its result.
 fn charge_table_bytes(&mut self,bytes:usize,external_reply:bool)->Result<u64,Error>{
  let machine=self.machine.as_ref().ok_or_else(||Error::Plan("inline table machine missing".into()))?;
  let memory=machine.managed_memory_bytes()?.checked_add(self.ancestor_bytes()?)
   .and_then(|live|live.checked_add(bytes)).ok_or(Error::MemoryExceeded)?;
  if memory>self.options.max_memory_bytes{return Err(Error::MemoryExceeded);}
  if self.options.shared.as_ref().is_some_and(|b|external_reply&&b.is_control()){
   self.check_control()?;
  }
  let work=1+bytes as u64/64;
  self.charge(work)?;
  self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(memory);
  self.stats.steps=self.stats.steps.saturating_add(work);
  Ok(work)
 }
 fn finish_table_point(&mut self,dest:nested::Reg,reply:Value,external:bool)->Result<u64,Error>{
  let machine=self.machine.as_ref().ok_or_else(||Error::Plan("inline table machine missing".into()))?;
  machine.kind(dest)?.validate_value(&reply).map_err(|e|Error::ReplyType(e.0))?;
  let bytes=crate::eval::logical_value_bytes(&reply)?;
  self.finish_checked_table_point(dest,reply,bytes,external)
 }
 fn finish_checked_table_point(&mut self,dest:nested::Reg,reply:Value,bytes:usize,external:bool)->Result<u64,Error>{
  let work=self.charge_table_bytes(bytes,external)?;
  let machine=self.machine.as_mut().unwrap().for_jit();
  machine.store_with_cost(dest,reply,Some(bytes))?;
  machine.cursor.next_op+=1;
  Ok(work)
 }
 fn resume_inner(&mut self,ticket:AwaitTicket,reply:Option<Value>,external:bool)->Result<(),Error>{
  if self.finished{return Err(Error::AlreadyFinished);}
  if let Err(error)=self.check_control(){self.finished=true;self.clear();return Err(error);}
  self.deadline_check_countdown=63;
  if !external && self.fast_proc_wait==Some(ticket) && self.native_fiber.is_some(){
   let bytes=boundary_bytes(reply.iter())?;
   let loading=1+(bytes as u64)/64;
   if bytes>self.options.max_memory_bytes{
    self.finished=true;self.clear();return Err(Error::MemoryExceeded);
   }
   self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(bytes);
   if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
   self.fast_proc_wait=None;
   self.native_fiber.as_mut().unwrap().pending_io_reply=match reply{
    Some(v)=>crate::cranelift_jit::fiber::FiberIoReply::HostPayload(v),
    None=>crate::cranelift_jit::fiber::FiberIoReply::None,
   };
   return Ok(());
  }
  if let Some((wait_ticket,dest))=self.fast_stackless_wait{
   if wait_ticket!=ticket{return Err(Error::StaleTicket);}
   if self.request.is_some(){return Err(Error::RequestNotTaken);}
   match (dest,reply.as_ref()){
    (None,None)=>{},
    (Some(d),Some(val))=>{
     if external{
      let shape=self.machine.as_ref().and_then(|m|m.function.kinds.get(d.0)).ok_or_else(||Error::Plan("inline await reg out of range".into()))?;
      shape.validate_value(val).map_err(|e|Error::ReplyType(e.0))?;
     }
    }
    _=>return Err(Error::ReplyType("Owned async reply presence mismatch".into())),
   }
   let bytes=boundary_bytes(reply.iter())?;
   let loading=1+(bytes as u64)/64;
   let machine_bytes=match self.machine.as_ref(){Some(m)=>m.managed_memory_bytes()?,None=>0};
   let ancestor=self.ancestor_bytes()?;
   let memory=bytes.checked_add(machine_bytes).and_then(|m|m.checked_add(ancestor)).ok_or(Error::MemoryExceeded)?;
   if memory>self.options.max_memory_bytes{self.finished=true;self.clear();return Err(Error::MemoryExceeded);}
   self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(memory);
   if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
   self.fast_stackless_wait=None;
   let machine=self.machine.as_mut().ok_or_else(||Error::Plan("inline await machine missing".into()))?.for_jit();
   if let (Some(dest),Some(val))=(dest,reply){
    machine.store(dest,val).map_err(Error::from)?;
   }
   machine.cursor.next_op+=1;
   return Ok(());
  }
  let waiting=self.waiting.as_ref().ok_or(Error::NotWaiting)?;
  if waiting.ticket!=ticket{return Err(Error::StaleTicket);}
  if self.request.is_some(){return Err(Error::RequestNotTaken);}
  if waiting.table_point{
   let dest=waiting.inline_dest.expect("inline table destination");
   let value=reply.ok_or_else(||Error::ReplyType("inline table reply missing".into()))?;
   return match self.finish_table_point(dest,value,external){
    Ok(_)=>{self.waiting=None;Ok(())},
    Err(error@Error::ReplyType(_))=>Err(error),
    Err(error)=>{self.finished=true;self.clear();Err(error)},
   };
  }
  if waiting.fast_tcp_read{
   if !matches!(reply.as_ref(),Some(Value::Ok(v)) if matches!(**v,Value::Bytes(_)))
    && !matches!(reply.as_ref(),Some(Value::Err(v)) if matches!(**v,Value::Text(_))){
    return Err(Error::ReplyType("Owned async tcp_read reply mismatch".into()));
   }
  }else if waiting.fast_tcp_write{
   if !matches!(reply.as_ref(),Some(Value::Ok(v)) if matches!(**v,Value::U64(_)))
    && !matches!(reply.as_ref(),Some(Value::Err(v)) if matches!(**v,Value::Text(_))){
    return Err(Error::ReplyType("Owned async tcp_write reply mismatch".into()));
   }
  }else if !external && self.native_fiber.is_some() && waiting.result.is_none() && reply.is_some(){
  }else{
   match (&waiting.result,reply.as_ref()){
    (None,None)=>{},
    (Some(shape),Some(value))=>{
     if external{shape.validate_value(value).map_err(|e|Error::ReplyType(e.0))?;}
    }
    _=>return Err(Error::ReplyType("Owned async reply presence mismatch".into())),
   }
  }
  if self.native_fiber.is_some(){
   let bytes=boundary_bytes(reply.iter())?;
   let loading=1+(bytes as u64)/64;
   if bytes>self.options.max_memory_bytes{
    self.finished=true;self.clear();return Err(Error::MemoryExceeded);
   }
   self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(bytes);
   if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
   self.waiting=None;
   self.native_fiber.as_mut().unwrap().pending_io_reply=match reply{Some(v)=>crate::cranelift_jit::fiber::FiberIoReply::HostPayload(v),None=>crate::cranelift_jit::fiber::FiberIoReply::None};
   return Ok(());
  }
  if waiting.retry_after_load{
   let dest=waiting.inline_dest.expect("code load retry destination");
   let _waiting=self.waiting.take().unwrap();
   match reply{
    Some(Value::Ok(_))=>return Ok(()),
    Some(Value::Err(msg))=>{
     let machine=self.machine.as_mut().ok_or_else(||Error::Plan("inline await machine missing".into()))?.for_jit();
     machine.write(dest,Value::Err(msg)).map_err(Error::from)?;
     machine.cursor.next_op+=1;
     return Ok(());
    }
    _=>return Err(Error::ReplyType("code load reply mismatch".into())),
   }
  }
  if waiting.inline_dest.is_some()||waiting.inline_unit{
   let dest=waiting.inline_dest;
   let bytes=boundary_bytes(reply.iter())?;
   let loading=1+(bytes as u64)/64;
   let machine_bytes=match self.machine.as_ref(){Some(m)=>m.managed_memory_bytes()?,None=>0};
   let ancestor=self.ancestor_bytes()?;
   let memory=bytes.checked_add(machine_bytes).and_then(|m|m.checked_add(ancestor)).ok_or(Error::MemoryExceeded)?;
   if memory>self.options.max_memory_bytes{
    self.finished=true;self.clear();return Err(Error::MemoryExceeded);
   }
   self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(memory);
   if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
   let _waiting=self.waiting.take().unwrap();
   let machine=self.machine.as_mut().ok_or_else(||Error::Plan("inline await machine missing".into()))?.for_jit();
   if let (Some(dest),Some(val))=(dest,reply){
    machine.store(dest,val).map_err(Error::from)?;
   }
   machine.cursor.next_op+=1;
   return Ok(());
  }
  let bytes=boundary_bytes(waiting.carry.iter().chain(reply.iter()))?;
  let loading=1+(bytes as u64)/64;
  let storage=self.plan.segments()[waiting.next].function.kinds.len()*(std::mem::size_of::<Option<Value>>()+std::mem::size_of::<usize>());
  let memory=bytes.checked_mul(2).and_then(|bytes|bytes.checked_add(storage))
   .and_then(|bytes|bytes.checked_add(self.ancestor_bytes().ok()?)).ok_or(Error::MemoryExceeded)?;
  if memory>self.options.max_memory_bytes{
   self.finished=true;self.clear();return Err(Error::MemoryExceeded);
  }
  self.stats.peak_memory_bytes=self.stats.peak_memory_bytes.max(memory);
  if let Err(error)=self.charge(loading){self.finished=true;self.clear();return Err(error);}
  let mut waiting=self.waiting.take().unwrap();
  if let Some(SegmentExit::Await{normal_slots:Some(slots),..})=self.plan.segments().get(self.segment).map(|s|&s.exit){
   let mut projected=Vec::with_capacity(slots.len()+usize::from(waiting.bind_result));
   let mut it=slots.iter().copied().peekable();
   for (idx,val) in waiting.carry.into_iter().enumerate(){
    if it.peek()==Some(&idx){projected.push(val);it.next();}
   }
   waiting.carry=projected;
  }
  if waiting.bind_result{waiting.carry.push(reply.unwrap());}
  let next=waiting.next;
  if let (Some(prepared),Some(machine))=(self.prepared_segments.as_ref().and_then(|s|s.get(next)),self.machine.as_mut()){
   machine.for_jit().switch_prepared_segment(prepared,waiting.carry)?;
   self.check_control()?;self.segment=next;return Ok(());
  }
  let buffers=self.spare_buffers.take().unwrap_or_default();
  let built=if let Some(prepared)=self.prepared_segments.as_ref().and_then(|s|s.get(next)){
   Machine::with_prepared_functions_reusing(Arc::clone(&self.code),prepared,waiting.carry,true,buffers).map_err(Error::from)
  }else{
   make_machine(Arc::clone(&self.code),&self.plan,next,waiting.carry,self.executable.as_deref(),buffers)
  };
  match built{
   Ok(machine)=>{
    if let Err(error)=self.check_control(){self.finished=true;self.clear();return Err(error);}
    self.machine=Some(machine.into());self.segment=next;Ok(())
   }
   Err(error)=>{self.finished=true;self.clear();Err(error)}
  }
 }
}

impl Drop for Frame{fn drop(&mut self){
 if let Some(lifetime)=self.lifetime.get(){lifetime.store(false,Ordering::Release);}
 // A completed reusable machine is no longer running. Release its
 // register storage, but never cache a Machine, executable or live Value.
 if self.finished&&self.reusable{self.recycle_machine();}
 if let Some(buffers)=self.spare_buffers.take(){buffers.recycle();}
}}

/// Keep rich request faults across the native callback ABI.
struct FrameHost<'a>{frame:&'a mut Frame,error:Option<Error>,send_host:Option<&'a dyn DirectSendHost>,#[allow(dead_code)] poll_budget:u32}
impl FrameHost<'_>{
 fn atomic_u64_point(&mut self,name:&str,args:&[nested::Reg],dest:nested::Reg)->Option<Result<(bool,u32),Fault>>{
  use crate::concurrent::AtomicU64Op;
  let op=AtomicU64Op::from_callee(name)?;
  let registry=self.send_host?.atomic_registry()?;
  let machine=self.frame.machine.as_ref()?;
  let (handle,arg)=match (op,args){
   (AtomicU64Op::Load,&[id])=>(id,0),
   (AtomicU64Op::Store|AtomicU64Op::FetchAdd,&[id,arg])=>{
    let Value::U64(arg)=*machine.read_ref(arg).ok()? else{return None;};
    (id,arg)
   }
   _=>return None,
  };
  let Value::U64(id)=*machine.read_ref(handle).ok()? else{return None;};
  let ValueShape::Result(ok,err)=machine.kind(dest).ok()? else{return None;};
  let store=matches!(op,AtomicU64Op::Store);
  if **err!=ValueShape::HeapText||**ok!=if store{ValueShape::Bool}else{ValueShape::U64}{return None;}
  let move_mask=machine.vectors.as_ref()
   .map_or(0u64,|v|v.call_move_mask(machine.cursor.block,machine.cursor.next_op));
  let slot=std::mem::size_of::<Value>();
  Some((||{
   let checked=self.frame.charge_table_bytes(args.len()*slot,false);
   let input=self.budget(checked)?;
   for (index,&reg) in args.iter().enumerate(){
    if (move_mask&(1<<index))!=0{self.frame.machine.as_mut().unwrap().take_return(reg)?;}
   }
   #[cfg(feature="actor-profile")]
   let result=crate::perf::request::table(false,||registry.atomic_u64(op,id,arg));
   #[cfg(not(feature="actor-profile"))]
   let result=registry.atomic_u64(op,id,arg);
   let output=match result{
    Ok(value)=>{
     let value=if store{Value::Bool(value!=0)}else{Value::U64(value)};
     self.frame.finish_checked_table_point(dest,Value::Ok(Box::new(value)),2*slot,true)
    }
    Err(error)=>self.frame.finish_table_point(dest,Value::Err(Box::new(Value::Text(error))),true),
   };
   let output=self.budget(output)?;
   Ok((true,(input+output).min(u64::from(u32::MAX)) as u32))
  })())
 }
 fn fast_table_put_point(&mut self,name:&str,args:&[nested::Reg],dest:nested::Reg)->Option<Result<(bool,u32),Fault>>{
  let (ordered,if_absent)=match name{
   "std::table::put"=>(false,false),
   "std::table::put_if_absent"=>(false,true),
   "std::ordered_set_table::put"=>(true,false),
   "std::ordered_set_table::put_if_absent"=>(true,true),
   _=>return None,
  };
  let &[id_reg,key_reg,val_reg]=args else{return None;};
  let host=self.send_host?;
  host.table_registry_owner()?;
  let machine=self.frame.machine.as_ref()?;
  let Value::U64(id)=*machine.read_ref(id_reg).ok()? else{return None;};
  let (Value::Bytes(_),Value::Bytes(_))=(machine.read_ref(key_reg).ok()?,machine.read_ref(val_reg).ok()?) else{return None;};
  let ValueShape::Result(ok,err)=machine.kind(dest).ok()? else{return None;};
  if **ok!=ValueShape::Bool||**err!=ValueShape::HeapText{return None;}
  let bytes=machine.register_bytes(id_reg).ok()?
   .checked_add(machine.register_bytes(key_reg).ok()?)?
   .checked_add(machine.register_bytes(val_reg).ok()?)?;
  let move_mask=machine.vectors.as_ref()
   .map_or(0u64,|v|v.call_move_mask(machine.cursor.block,machine.cursor.next_op));
  let slot=std::mem::size_of::<Value>();
  Some((||{
   let checked=self.frame.charge_table_bytes(bytes,false);
   let input=self.budget(checked)?;
   let outcome={
    let machine=self.frame.machine.as_ref().unwrap();
    let Value::Bytes(key)=machine.read_ref(key_reg)? else{unreachable!()};
    let Value::Bytes(val)=machine.read_ref(val_reg)? else{unreachable!()};
    host.table_put_raw(ordered,id,key.as_slice(),val.as_slice(),if_absent)
   };
   let Some(result)=outcome else{
    let machine=self.frame.machine.as_mut().unwrap();
    let mut values=Vec::with_capacity(3);
    for (index,&reg) in args.iter().enumerate(){
     values.push(if (move_mask&(1<<index))!=0{machine.take_return(reg)?}else{machine.read(reg)?});
    }
    self.suspend_inline(name,values,dest)?;
    return Ok((false,input.min(u64::from(u32::MAX)) as u32));
   };
   for (index,&reg) in args.iter().enumerate(){
    if (move_mask&(1<<index))!=0{self.frame.machine.as_mut().unwrap().take_return(reg)?;}
   }
   let output=match result{
    Ok(v)=>self.frame.finish_checked_table_point(dest,Value::Ok(Box::new(Value::Bool(v))),2*slot,true),
    Err(error)=>self.frame.finish_table_point(dest,Value::Err(Box::new(Value::Text(error))),true),
   };
   let output=self.budget(output)?;
   Ok((true,(input+output).min(u64::from(u32::MAX)) as u32))
  })())
 }
 fn budget<T>(&mut self,result:Result<T,Error>)->Result<T,Fault>{
  result.map_err(|error|{self.error=Some(error);Fault::ExplicitTrap})
 }
 fn suspend_inline(&mut self,name:&str,arguments:Vec<Value>,dest:nested::Reg)->Result<(),Fault>{
  let frame=&mut self.frame;
  let result=(||{
   frame.check_control()?;
   if frame.invocation==0{frame.invocation=fresh_invocation()?;}
   frame.ordinal=frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
   let ticket=AwaitTicket{invocation:frame.invocation,ordinal:frame.ordinal,version:frame.code.version,release:frame.code.release_id};
   let result_shape=frame.machine.as_ref().and_then(|m|m.function.kinds.get(dest.0).cloned().map(Arc::new));
   frame.request=Some(AwaitRequest{ticket,callee:name.to_owned(),arguments,result_shape:result_shape.clone()});
   frame.waiting=Some(Waiting{ticket,carry:Vec::new(),result:result_shape,bind_result:true,next:frame.segment,inline_dest:Some(dest),inline_unit:false,table_point:celc_async_mir::owned::table_point(name).is_some(),retry_after_load:false,fast_tcp_read:false,fast_tcp_write:false,inline_callee:Some(name.to_owned())});
   Ok(())
  })();
  self.budget(result)
 }
 fn suspend_inline_code_load(&mut self,module_atom:Value,dest:nested::Reg)->Result<(),Fault>{
  let frame=&mut self.frame;
  let result=(||{
   frame.check_control()?;
   if frame.invocation==0{frame.invocation=fresh_invocation()?;}
   frame.ordinal=frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
   let ticket=AwaitTicket{invocation:frame.invocation,ordinal:frame.ordinal,version:frame.code.version,release:frame.code.release_id};
   let result_shape=Some(Arc::new(ValueShape::Result(Box::new(ValueShape::Bool),Box::new(ValueShape::HeapText))));
   frame.request=Some(AwaitRequest{ticket,callee:nested::CODE_APPLY.to_owned(),arguments:vec![module_atom],result_shape:result_shape.clone()});
   frame.waiting=Some(Waiting{ticket,carry:Vec::new(),result:result_shape,bind_result:true,next:frame.segment,inline_dest:Some(dest),inline_unit:false,table_point:false,retry_after_load:true,fast_tcp_read:false,fast_tcp_write:false,inline_callee:Some(nested::CODE_APPLY.to_owned())});
   Ok(())
  })();
  self.budget(result)
 }
 fn suspend_inline_unit(&mut self,name:&str,arguments:Vec<Value>)->Result<(),Fault>{
  let frame=&mut self.frame;
  let result=(||{
   frame.check_control()?;
   if frame.invocation==0{frame.invocation=fresh_invocation()?;}
   frame.ordinal=frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
   let ticket=AwaitTicket{invocation:frame.invocation,ordinal:frame.ordinal,version:frame.code.version,release:frame.code.release_id};
   frame.request=Some(AwaitRequest{ticket,callee:name.to_owned(),arguments,result_shape:None});
   frame.waiting=Some(Waiting{ticket,carry:Vec::new(),result:None,bind_result:false,next:frame.segment,inline_dest:None,inline_unit:true,table_point:false,retry_after_load:false,fast_tcp_read:false,fast_tcp_write:false,inline_callee:Some(name.to_owned())});
   Ok(())
  })();
  self.budget(result)
 }
}
fn binary_reader_width(name:&str)->Option<usize>{
 celc_parser::value_builtins::ValueBuiltin::from_name(name).and_then(crate::eval::binary_reader_width)
}
/// Memory preflight still bounds the parallel copy group. Moving a scalar
/// sequence does not copy its allocation. Result merges use the selected inputs.
fn phi_operand_cost(machine: &Machine, frame_work: u64) -> Result<u64, Error> {
    let block = &machine.function.blocks[machine.cursor.block];
    let edge = machine.cursor.predecessor.and_then(|from|
        machine.vectors.as_ref()?.phi_edge(machine.cursor.block, from));
    let mut bytes = 0usize;
    let mut has_result = false;
    let mut has_copy = false;
    for op in &block.operations {
        let nested::Op::Phi { dest, sources } = op else { break };
        if crate::jit_fuel::fixed_instruction(&machine.function, op) { continue; }
        let Some((_, source)) = sources.iter().find(|(p, _)| Some(p.0) == machine.cursor.predecessor) else {
            return Ok(frame_work);
        };
        if source == dest { continue; }
        if machine.registers[dest.0].is_none()
            && crate::jit_fuel::scalar_sequence(&machine.function.kinds[dest.0])
            && edge.is_some_and(|edge| edge.assignments.iter().any(|p|
                p.dest == *dest && matches!(p.transfer, celc_mir::vector_liveness::Transfer::Move)))
        {
            continue;
        }
        has_copy = true;
        has_result |= matches!(machine.function.kinds[dest.0], ValueShape::Result(..));
        bytes = bytes.checked_add(machine.register_bytes(*source)?).ok_or(Error::MemoryExceeded)?;
    }
    Ok(if !has_copy { 0 } else if has_result { 1 + bytes as u64 / 64 } else { frame_work })
}
impl crate::resumable_jit::Host for FrameHost<'_>{
 fn machine(&mut self)->&mut Machine{self.frame.machine.as_mut().expect("active async segment").for_jit()}
 fn before(&mut self,op:Option<&nested::Op>,reduction:Option<crate::jit_fuel::Reduction>)->Result<u32,Fault>{
  let frame=&mut self.frame;
  if let Some(nested::Op::CallUnit{name,..})=op{
   if celc_async_mir::owned::is_direct_send(name){
    let result=frame.charge(1).map(|()|{frame.stats.steps=frame.stats.steps.saturating_add(1);1});
    return self.budget(result);
   }
  }
  let result=(||{
   let(work,memory)=frame.instruction_budget(op)?;
   if memory>frame.options.max_memory_bytes{return Err(Error::MemoryExceeded);}
   frame.stats.peak_memory_bytes=frame.stats.peak_memory_bytes.max(memory);
   let fuel=if let Some(r)=reduction{
    use crate::jit_fuel::ExtraCost;
    let extra=match r.extra{
     ExtraCost::None=>0,
     ExtraCost::Operands=>{
      if op.is_some(){work}else{phi_operand_cost(frame.machine.as_ref().expect("active segment"),work)?}
     }
     ExtraCost::InPlaceIndex=>{
      let Some(nested::Op::WithIndex{source,dest,..})=op else{unreachable!("index update reduction requires its operation")};
      let machine=frame.machine.as_ref().expect("active segment");
      if machine.can_replace_scalar_index(*source,*dest){1}else{work}
     }
     ExtraCost::ValueCall=>{
      let Some(nested::Op::Call{name,args,..})=op else{unreachable!("value call cost requires a call site")};
      let input=if let Some(width)=binary_reader_width(name){width as u64}else{
        let machine=frame.machine.as_ref().expect("active segment");
        let mut total=0u64;
        for &reg in args{
         let shape=&machine.function.kinds[reg.0];
         let work=crate::eval::typed_value_work(machine.read_ref(reg)?,shape)?;
         total=total.saturating_add(work);
        }
        total
      };
      crate::eval::value_call_budget(0,input).map_err(|_|Error::MemoryExceeded)?.0
     }
    };
    r.base.saturating_add(extra)
   }else{work};
   if fuel!=0{
    frame.charge(fuel)?;
    frame.stats.steps=frame.stats.steps.saturating_add(fuel);
   }else if matches!(op,Some(nested::Op::Call{..}|nested::Op::CallUnit{..})){
    frame.check_control_throttled()?;
   }
   // Match the Scalar kernel's reduction accounting. Logical work is the
   // observable scheduling contract, including dynamic collection costs.
   // A bulk site may finish atomically and saturate the current slice.
   Ok(fuel.min(u64::from(u32::MAX)) as u32)
  })();
  self.budget(result)
 }
 fn before_planned(&mut self,plan:&crate::resumable_jit::PlannedBudget,op:Option<&nested::Op>,reduction:Option<crate::jit_fuel::Reduction>)->Result<u32,Fault>{
  #[cfg(test)]
  if self.frame.generic_jit_only{return self.before(op,reduction);}
  let _=reduction;
  let frame=&mut self.frame;
  let checked=(||{
   let machine=frame.machine.as_ref().expect("active async segment");
   let (fuel,scratch)=plan.costs(machine)?;
   let memory=machine.managed_memory_bytes()?.checked_add(frame.ancestor_bytes()?)
    .and_then(|bytes|bytes.checked_add(scratch)).ok_or(Error::MemoryExceeded)?;
   if memory>frame.options.max_memory_bytes{return Err(Error::MemoryExceeded);}
   frame.stats.peak_memory_bytes=frame.stats.peak_memory_bytes.max(memory);
   if fuel!=0{
    frame.charge(fuel)?;
    frame.stats.steps=frame.stats.steps.saturating_add(fuel);
   }else if matches!(op,Some(nested::Op::Call{..}|nested::Op::CallUnit{..})){
    frame.check_control_throttled()?;
   }
   Ok(fuel.min(u64::from(u32::MAX)) as u32)
  })();
  self.budget(checked)
 }
 fn after(&mut self)->Result<(),Fault>{
  let frame=&mut self.frame;
  let result=(||{
   let machine=frame.machine.as_ref().expect("active async segment");
   frame.stats.max_depth=frame.stats.max_depth.max(frame.parents.len()+machine.call_depth());
   let memory=machine.managed_memory_bytes()?.checked_add(frame.ancestor_bytes()?).ok_or(Error::MemoryExceeded)?;
   if memory>frame.options.max_memory_bytes{return Err(Error::MemoryExceeded);}
   frame.stats.peak_memory_bytes=frame.stats.peak_memory_bytes.max(memory);Ok(())
  })();
  self.budget(result)
 }
 fn direct_send(&mut self,name:&str,args:&[nested::Reg])->Result<(),Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  let machine=self.frame.machine.as_mut().expect("active async segment");
  let move_mask=machine.vectors.as_ref()
   .map_or(0u64,|v|v.call_move_mask(machine.cursor.block,machine.cursor.next_op));
  send_from_machine(self.send_host,name,args,&self.frame.options,machine,move_mask)?;
  machine.cursor.next_op+=1;
  Ok(())
 }
 fn table_point(&mut self,name:&str,args:&[nested::Reg],dest:nested::Reg)->Result<(bool,u32),Fault>{
  if let Some(result)=self.atomic_u64_point(name,args,dest){return result;}
  if let Some(result)=self.fast_table_put_point(name,args,dest){return result;}
  if !celc_async_mir::owned::table_point(name).is_some_and(|point|point.arguments==args.len()&&args.len()<=8){
   return Err(Fault::InvalidPlan("invalid managed table call".into()));
  }
  let machine=self.frame.machine.as_ref().expect("active table frame");
  let mut bytes=0usize;
  for &reg in args{bytes=bytes.checked_add(machine.register_bytes(reg)?).ok_or(Fault::MemoryExceeded)?;}
  let checked=self.frame.charge_table_bytes(bytes,false);
  let input=self.budget(checked)?;
  let machine=self.frame.machine.as_mut().unwrap();
  let move_mask=machine.vectors.as_ref()
   .map_or(0u64,|v|v.call_move_mask(machine.cursor.block,machine.cursor.next_op));
  let mut values=[Value::None,Value::None,Value::None,Value::None,Value::None,Value::None,Value::None,Value::None];
  for (i,(slot,&reg)) in values.iter_mut().zip(args).enumerate(){
   *slot=if i<64&&(move_mask&(1u64<<i))!=0{machine.take_return(reg)?}else{machine.read(reg)?};
  }
  if let Some(host)=self.send_host{
   let result=host.table_point(name,&mut values[..args.len()],Some(machine.kind(dest)?))?;
   if let Some(reply)=result{
    drop(values);
    let result=self.frame.finish_table_point(dest,reply,true);
    let output=self.budget(result)?;
    return Ok((true,(input+output).min(u64::from(u32::MAX)) as u32));
   }
  }
  self.suspend_inline(name,values.into_iter().take(args.len()).collect(),dest)?;
  Ok((false,input.min(u64::from(u32::MAX)) as u32))
 }
 fn packet4_io(&mut self,name:&str,args:&[nested::Reg],dest:nested::Reg)->Result<bool,Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  if let Some(host)=self.send_host{
   if name==celc_async_mir::builtins::TCP_READ_FRAMES{
    if let &[h,l,m]=args{
     let machine=self.frame.machine.as_ref().expect("active async segment");
     if let (Ok(Value::U64(handle)),Ok(Value::U64(limit)),Ok(Value::U64(max_frames)))=(machine.read_ref(h),machine.read_ref(l),machine.read_ref(m)){
      if let Some(frames)=host.packet4_read_inline(*handle,*limit as usize,*max_frames as usize){
       let payload=match frames{
        None=>Value::None,
        Some((backing,ranges))=>{
         let capacity=ranges.len();
         let elements=celc_mir::sum_layout::SharedBytes::from_batch_arc(backing,&ranges)
          .into_iter().map(Value::Bytes).collect();
         Value::Some(Box::new(Value::Vector{elements,capacity}))
        }
       };
       let machine=self.machine();
       machine.store_ok(dest,payload)?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::TCP_WRITE_FRAMES{
    if let &[h,v]=args{
     let machine=self.frame.machine.as_ref().expect("active async segment");
     if let (Ok(Value::U64(handle)),Ok(Value::Vector{elements,..}))=(machine.read_ref(h),machine.read_ref(v)){
      match host.packet4_write_inline(*handle,elements){
       cel_net::sockets::DirectWrite::Complete(written)=>{
        let machine=self.machine();
        machine.store_ok(dest,Value::U64(written))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       cel_net::sockets::DirectWrite::Partial(partial)=>{
        self.frame.pending_partial_write=Some(partial);
       }
       cel_net::sockets::DirectWrite::Retry=>{}
      }
     }
    }
   }else if name==celc_async_mir::builtins::TCP_READ{
    if let &[h,l]=args{
     let parsed={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      match (machine.read_ref(h),machine.read_ref(l)){
       (Ok(Value::U64(handle)),Ok(Value::U64(limit)))
        if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::Binary&&**err==ValueShape::HeapText)
        =>Some((*handle,*limit as usize)),
       _=>None,
      }
     };
     if let Some((handle,limit))=parsed{
      let prep=(||{
       self.frame.check_control()?;
       if self.frame.invocation==0{self.frame.invocation=fresh_invocation()?;}
       let next_ordinal=self.frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
       let ticket=AwaitTicket{invocation:self.frame.invocation,ordinal:next_ordinal,version:self.frame.code.version,release:self.frame.code.release_id};
       Ok((next_ordinal,ticket))
      })();
      let (next_ordinal,ticket)=self.budget(prep)?;
      match host.tcp_read_or_arm_inline(handle,limit,ticket,self.frame.options.deadline)?{
       TcpReadInlineOutcome::Immediate(bytes)=>{
        let machine=self.machine();
        machine.store_ok(dest,Value::Bytes(bytes))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       TcpReadInlineOutcome::ImmediateInline{len,buf}=>{
        let bytes=celc_mir::sum_layout::SharedBytes::from_slice_pooled(&buf[..len as usize]);
        let machine=self.machine();
        machine.store_ok(dest,Value::Bytes(bytes))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       TcpReadInlineOutcome::Armed=>{
        self.frame.ordinal=next_ordinal;
        self.frame.waiting=Some(Waiting{ticket,carry:Vec::new(),result:None,bind_result:true,next:self.frame.segment,inline_dest:Some(dest),inline_unit:false,table_point:false,retry_after_load:false,fast_tcp_read:true,fast_tcp_write:false,inline_callee:None});
        return Ok(false);
       }
       TcpReadInlineOutcome::Fallback=>{}
      }
     }
    }
   }else if name==celc_async_mir::builtins::TCP_CLOSE{
    if let &[h]=args{
     let handle={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      match machine.read_ref(h){
       Ok(Value::U64(handle))
        if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::Bool&&**err==ValueShape::HeapText)
        =>Some(*handle),
       _=>None,
      }
     };
     if let Some(handle)=handle{
      if let Some(closed)=host.tcp_close_inline(handle){
       let machine=self.machine();
       machine.store_ok(dest,Value::Bool(closed))?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::TCP_SET_NODELAY{
    if let &[h,e]=args{
     let parsed={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      match (machine.read_ref(h),machine.read_ref(e)){
       (Ok(Value::U64(handle)),Ok(Value::Bool(enabled)))
        if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::Bool&&**err==ValueShape::HeapText)
        =>Some((*handle,*enabled)),
       _=>None,
      }
     };
     if let Some((handle,enabled))=parsed{
      if let Some(ok)=host.tcp_set_nodelay_inline(handle,enabled){
       let machine=self.machine();
       machine.store_ok(dest,Value::Bool(ok))?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::TCP_CONNECT{
    if let &[a]=args{
     let addr_ok={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      matches!(machine.read_ref(a),Ok(Value::Text(_)))
       && matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::U64&&**err==ValueShape::HeapText)
     };
     if addr_ok{
      let prep=(||{
       self.frame.check_control()?;
       if self.frame.invocation==0{self.frame.invocation=fresh_invocation()?;}
       let next_ordinal=self.frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
       let ticket=AwaitTicket{invocation:self.frame.invocation,ordinal:next_ordinal,version:self.frame.code.version,release:self.frame.code.release_id};
       Ok((next_ordinal,ticket))
      })();
      match prep{
       Ok((next_ordinal,ticket))=>{
        let deadline=self.frame.options.deadline;
        let outcome={
         let machine=self.frame.machine.as_ref().expect("active async segment");
         let Ok(Value::Text(addr))=machine.read_ref(a) else{unreachable!()};
         host.tcp_connect_or_arm_inline(addr.as_str(),ticket,deadline)
        };
        match outcome{
         Ok(TcpConnectInlineOutcome::Immediate(handle))=>{
          self.frame.ordinal=next_ordinal;
          let machine=self.machine();
          machine.store_ok(dest,Value::U64(handle))?;
          machine.cursor.next_op+=1;
          return Ok(true);
         }
         Ok(TcpConnectInlineOutcome::Err(msg))=>{
          self.frame.ordinal=next_ordinal;
          let machine=self.machine();
          machine.write(dest,Value::Err(crate::box_value(Value::Text(msg))))?;
          machine.cursor.next_op+=1;
          return Ok(true);
         }
         Ok(TcpConnectInlineOutcome::Armed)=>{
          self.frame.ordinal=next_ordinal;
          self.frame.waiting=Some(Waiting{
           ticket,carry:Vec::new(),result:None,bind_result:true,next:self.frame.segment,
           inline_dest:Some(dest),inline_unit:false,table_point:false,retry_after_load:false,
           fast_tcp_read:false,fast_tcp_write:true,inline_callee:None,
          });
          return Ok(false);
         }
         Ok(TcpConnectInlineOutcome::Fallback)=>{}
         Err(fault)=>{return Err(fault);}
        }
       }
       Err(err)=>{self.error=Some(err);return Ok(false);}
      }
     }
    }
   }else if name==celc_async_mir::builtins::DNS_RESOLVE{
    if let &[h,p]=args{
     let parsed={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      match (machine.read_ref(h),machine.read_ref(p)){
       (Ok(Value::Text(host)),Ok(Value::U64(port)))
        if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if matches!(ok.as_ref(),ValueShape::Vector(inner) if **inner==ValueShape::HeapText)&&**err==ValueShape::HeapText)
        =>Some((host.as_str(),*port)),
       _=>None,
      }
     };
     if let Some((host_str,port))=parsed{
      if let Some(res)=host.dns_resolve_inline(host_str,port){
       let addr=res?;
       let machine=self.machine();
       machine.store_ok(dest,Value::Vector{elements:vec![Value::Text(addr)].into(),capacity:1})?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::STORE_GET{
    if let &[h,k]=args{
     let valid={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      matches!((machine.read_ref(h),machine.read_ref(k)),(Ok(Value::U64(_)),Ok(Value::Bytes(_))))
       && matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if matches!(ok.as_ref(),ValueShape::Option(inner) if **inner==ValueShape::Binary)&&**err==ValueShape::HeapText)
     };
     if valid{
      let outcome={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       let (Ok(Value::U64(handle)),Ok(Value::Bytes(key)))=(machine.read_ref(h),machine.read_ref(k)) else{unreachable!()};
       host.store_get_inline(*handle,key.as_ref())
      };
      if let Some(res)=outcome{
       let val=match res?{
        Ok(Some(bytes))=>Value::Ok(Box::new(Value::Some(Box::new(Value::Bytes(bytes))))),
        Ok(None)=>Value::Ok(Box::new(Value::None)),
        Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
       };
       let machine=self.machine();
       machine.store(dest,val)?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::STORE_READ{
    if let &[h,s]=args{
     let parsed={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      match (machine.read_ref(h),machine.read_ref(s)){
       (Ok(Value::U64(handle)),Ok(Value::U64(seq)))
        if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if matches!(ok.as_ref(),ValueShape::Option(inner) if **inner==ValueShape::Binary)&&**err==ValueShape::HeapText)
        =>Some((*handle,*seq)),
       _=>None,
      }
     };
     if let Some((handle,seq))=parsed{
      if let Some(res)=host.store_read_inline(handle,seq){
       let val=match res?{
        Ok(Some(bytes))=>Value::Ok(Box::new(Value::Some(Box::new(Value::Bytes(bytes))))),
        Ok(None)=>Value::Ok(Box::new(Value::None)),
        Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
       };
       let machine=self.machine();
       machine.store(dest,val)?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::STORE_PUT{
    if let &[h,k,v]=args{
     let valid={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      matches!((machine.read_ref(h),machine.read_ref(k),machine.read_ref(v)),(Ok(Value::U64(_)),Ok(Value::Bytes(_)),Ok(Value::Bytes(_))))
       && matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::Bool&&**err==ValueShape::HeapText)
     };
     if valid{
      let outcome={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       let (Ok(Value::U64(handle)),Ok(Value::Bytes(key)),Ok(Value::Bytes(val)))=(machine.read_ref(h),machine.read_ref(k),machine.read_ref(v)) else{unreachable!()};
       host.store_put_inline(*handle,key.as_ref(),val.as_ref())
      };
      if let Some(res)=outcome{
       let val=match res?{
        Ok(ok)=>Value::Ok(Box::new(Value::Bool(ok))),
        Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
       };
       let machine=self.machine();
       machine.store(dest,val)?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::STORE_APPEND{
    if let &[h,v]=args{
     let valid={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      matches!((machine.read_ref(h),machine.read_ref(v)),(Ok(Value::U64(_)),Ok(Value::Bytes(_))))
       && matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::U64&&**err==ValueShape::HeapText)
     };
     if valid{
      let outcome={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       let (Ok(Value::U64(handle)),Ok(Value::Bytes(val)))=(machine.read_ref(h),machine.read_ref(v)) else{unreachable!()};
       host.store_append_inline(*handle,val.as_ref())
      };
      if let Some(res)=outcome{
       let val=match res?{
        Ok(seq)=>Value::Ok(Box::new(Value::U64(seq))),
        Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
       };
       let machine=self.machine();
       machine.store(dest,val)?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::STORE_REMOVE{
    if let &[h,k]=args{
     let valid={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      matches!((machine.read_ref(h),machine.read_ref(k)),(Ok(Value::U64(_)),Ok(Value::Bytes(_))))
       && matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::Bool&&**err==ValueShape::HeapText)
     };
     if valid{
      let outcome={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       let (Ok(Value::U64(handle)),Ok(Value::Bytes(key)))=(machine.read_ref(h),machine.read_ref(k)) else{unreachable!()};
       host.store_remove_inline(*handle,key.as_ref())
      };
      if let Some(res)=outcome{
       let val=match res?{
        Ok(existed)=>Value::Ok(Box::new(Value::Bool(existed))),
        Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
       };
       let machine=self.machine();
       machine.store(dest,val)?;
       machine.cursor.next_op+=1;
       return Ok(true);
      }
     }
    }
   }else if name==celc_async_mir::builtins::UDP_SEND{
    if let &[h,ip,p,d]=args{
     let valid={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      matches!((machine.read_ref(h),machine.read_ref(ip),machine.read_ref(p),machine.read_ref(d)),(Ok(Value::U64(_)),Ok(Value::Text(_)),Ok(Value::U64(_)),Ok(Value::Bytes(_))))
       && matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::U64&&**err==ValueShape::HeapText)
     };
     if valid{
      let outcome={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       let (Ok(Value::U64(handle)),Ok(Value::Text(ip_str)),Ok(Value::U64(port)),Ok(Value::Bytes(data)))=(machine.read_ref(h),machine.read_ref(ip),machine.read_ref(p),machine.read_ref(d)) else{unreachable!()};
       host.udp_send_inline(*handle,ip_str.as_str(),*port,data.as_ref())?
      };
      match outcome{
       UdpSendInlineOutcome::Immediate(n)=>{
        let machine=self.machine();
        machine.store_ok(dest,Value::U64(n))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       UdpSendInlineOutcome::Err(msg)=>{
        let machine=self.machine();
        machine.store(dest,Value::Err(Box::new(Value::Text(msg))))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       UdpSendInlineOutcome::Fallback=>{}
      }
     }
    }
   }else if name==celc_async_mir::builtins::UDP_RECV{
    if let &[h,r]=args{
     let parsed={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      match (machine.read_ref(h),machine.read_ref(r)){
       (Ok(Value::U64(handle)),Ok(Value::U64(req)))
        if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if matches!(ok.as_ref(),ValueShape::Struct{fields,..} if fields.len()==3)&&**err==ValueShape::HeapText)
        =>Some((*handle,*req)),
       _=>None,
      }
     };
     if let Some((handle,requested))=parsed{
      let prep=(||{
       self.frame.check_control()?;
       if self.frame.invocation==0{self.frame.invocation=fresh_invocation()?;}
       let next_ordinal=self.frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
       let ticket=AwaitTicket{invocation:self.frame.invocation,ordinal:next_ordinal,version:self.frame.code.version,release:self.frame.code.release_id};
       Ok((next_ordinal,ticket))
      })();
      let (next_ordinal,ticket)=self.budget(prep)?;
      match host.udp_recv_or_arm_inline(handle,requested,ticket,self.frame.options.deadline)?{
       UdpRecvInlineOutcome::Immediate{from_ip,from_port,bytes}=>{
        let machine=self.machine();
        machine.store_ok(dest,Value::Record(vec![Value::Text(from_ip),Value::U64(from_port),Value::Bytes(bytes)]))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       UdpRecvInlineOutcome::Err(msg)=>{
        let machine=self.machine();
        machine.store(dest,Value::Err(Box::new(Value::Text(msg))))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       UdpRecvInlineOutcome::Armed=>{
        self.frame.ordinal=next_ordinal;
        self.frame.waiting=Some(Waiting{ticket,carry:Vec::new(),result:None,bind_result:true,next:self.frame.segment,inline_dest:Some(dest),inline_unit:false,table_point:false,retry_after_load:false,fast_tcp_read:true,fast_tcp_write:false,inline_callee:Some(celc_async_mir::builtins::UDP_RECV.to_owned())});
        return Ok(false);
       }
       UdpRecvInlineOutcome::Fallback=>{}
      }
     }
    }
   }else if name==celc_async_mir::builtins::WS_SEND{
    if let &[h,op,b]=args{
     let valid={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      matches!((machine.read_ref(h),machine.read_ref(op),machine.read_ref(b)),(Ok(Value::U64(_)),Ok(Value::U64(_)),Ok(Value::Bytes(_))))
       && matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::Bool&&**err==ValueShape::HeapText)
     };
     if valid{
      let outcome={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       let (Ok(Value::U64(handle)),Ok(Value::U64(opcode)),Ok(Value::Bytes(body)))=(machine.read_ref(h),machine.read_ref(op),machine.read_ref(b)) else{unreachable!()};
       host.ws_send_inline(*handle,*opcode,body)?
      };
      match outcome{
       WsSendInlineOutcome::Immediate(ok)=>{
        let machine=self.machine();
        machine.store_ok(dest,Value::Bool(ok))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       WsSendInlineOutcome::Err(msg)=>{
        let machine=self.machine();
        machine.store(dest,Value::Err(Box::new(Value::Text(msg))))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       WsSendInlineOutcome::Fallback=>{}
      }
     }
    }
   }else if name==celc_async_mir::builtins::WS_RECV{
    if let &[h]=args{
     let parsed={
      let machine=self.frame.machine.as_ref().expect("active async segment");
      match machine.read_ref(h){
       Ok(Value::U64(handle))
        if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if matches!(ok.as_ref(),ValueShape::Vector(inner) if **inner==ValueShape::Binary)&&**err==ValueShape::HeapText)
        =>Some(*handle),
       _=>None,
      }
     };
     if let Some(handle)=parsed{
      let prep=(||{
       self.frame.check_control()?;
       if self.frame.invocation==0{self.frame.invocation=fresh_invocation()?;}
       let next_ordinal=self.frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
       let ticket=AwaitTicket{invocation:self.frame.invocation,ordinal:next_ordinal,version:self.frame.code.version,release:self.frame.code.release_id};
       Ok((next_ordinal,ticket))
      })();
      let (next_ordinal,ticket)=self.budget(prep)?;
      match host.ws_recv_or_arm_inline(handle,ticket,self.frame.options.deadline)?{
       WsRecvInlineOutcome::Immediate{opcode,body}=>{
        let machine=self.machine();
        machine.store_ok(dest,Value::Vector{
         elements:vec![Value::Bytes(vec![opcode].into()),Value::Bytes(body)].into(),
         capacity:2,
        })?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       WsRecvInlineOutcome::Err(msg)=>{
        let machine=self.machine();
        machine.store(dest,Value::Err(Box::new(Value::Text(msg))))?;
        machine.cursor.next_op+=1;
        return Ok(true);
       }
       WsRecvInlineOutcome::Armed=>{
        self.frame.ordinal=next_ordinal;
        self.frame.waiting=Some(Waiting{ticket,carry:Vec::new(),result:None,bind_result:true,next:self.frame.segment,inline_dest:Some(dest),inline_unit:false,table_point:false,retry_after_load:false,fast_tcp_read:true,fast_tcp_write:false,inline_callee:Some(celc_async_mir::builtins::WS_RECV.to_owned())});
        return Ok(false);
       }
       WsRecvInlineOutcome::Fallback=>{}
      }
     }
    }
   }else if name==celc_async_mir::builtins::TCP_WRITE{
    if let &[h,b]=args{
     if self.frame.pending_partial_write.is_none(){
      let parsed={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       match (machine.read_ref(h),machine.read_ref(b)){
        (Ok(Value::U64(handle)),Ok(Value::Bytes(_)))
         if matches!(machine.function.kinds.get(dest.0),Some(ValueShape::Result(ok,err)) if **ok==ValueShape::U64&&**err==ValueShape::HeapText)
         =>Some(*handle),
        _=>None,
       }
      };
      if let Some(handle)=parsed{
       let prep=(||{
        self.frame.check_control()?;
        if self.frame.invocation==0{self.frame.invocation=fresh_invocation()?;}
        let next_ordinal=self.frame.ordinal.checked_add(1).ok_or(Error::TicketExhausted)?;
        let ticket=AwaitTicket{invocation:self.frame.invocation,ordinal:next_ordinal,version:self.frame.code.version,release:self.frame.code.release_id};
        Ok((next_ordinal,ticket))
       })();
       let (next_ordinal,ticket)=self.budget(prep)?;
       let outcome={
        let machine=self.frame.machine.as_ref().expect("active async segment");
        let Ok(Value::Bytes(bytes))=machine.read_ref(b) else{unreachable!()};
        host.tcp_write_or_arm_inline(handle,bytes,ticket,self.frame.options.deadline)?
       };
       match outcome{
        TcpWriteInlineOutcome::Immediate(written)=>{
         let machine=self.machine();
         machine.store_ok(dest,Value::U64(written))?;
         machine.cursor.next_op+=1;
         return Ok(true);
        }
        TcpWriteInlineOutcome::Armed=>{
         self.frame.ordinal=next_ordinal;
         self.frame.waiting=Some(Waiting{ticket,carry:Vec::new(),result:None,bind_result:true,next:self.frame.segment,inline_dest:Some(dest),inline_unit:false,table_point:false,retry_after_load:false,fast_tcp_read:false,fast_tcp_write:true,inline_callee:None});
         return Ok(false);
        }
        TcpWriteInlineOutcome::Fallback(partial)=>{
         if let Some(partial)=partial{self.frame.pending_partial_write=Some(partial);}
        }
       }
      }
     }
    }
   }
  }
  let values={
   let machine=self.frame.machine.as_ref().expect("active async segment");
   args.iter().map(|&reg|machine.read(reg)).collect::<Result<Vec<_>,_>>()?
  };
  self.suspend_inline(name,values,dest)?;
  Ok(false)
 }
 fn proc_point(&mut self,name:&str,args:&[nested::Reg],dest:Option<nested::Reg>)->Result<bool,Fault>{
  self.proc_point_fast(name,ProcFastOp::classify(name),args,dest)
 }
 fn proc_point_fast(&mut self,name:&str,fast_op:ProcFastOp,args:&[nested::Reg],dest:Option<nested::Reg>)->Result<bool,Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  let mut inline_buf:[Value;4]=[Value::None,Value::None,Value::None,Value::None];
  let mut heap_buf:Vec<Value>=Vec::new();
  {
   let machine=self.frame.machine.as_mut().expect("active async segment");
   let move_mask=machine.vectors.as_ref()
    .map_or(0u64,|v|v.call_move_mask(machine.cursor.block,machine.cursor.next_op));
   if args.len()<=4{
    for (i,&reg) in args.iter().enumerate(){
     let v=if (move_mask&(1u64<<i))!=0{machine.take_return(reg)?}else{machine.read(reg)?};
     inline_buf[i]=v;
    }
   }else{
    heap_buf.reserve_exact(args.len());
    for (i,&reg) in args.iter().enumerate(){
     let v=if i<64&&(move_mask&(1u64<<i))!=0{machine.take_return(reg)?}else{machine.read(reg)?};
     heap_buf.push(v);
    }
   }
  }
  let values_slice:&mut [Value]=if args.len()<=4{
   &mut inline_buf[..args.len()]
  }else{
   &mut heap_buf[..]
  };
  if let Some(host)=self.send_host{
   let checked=self.frame.check_control_throttled();
   self.budget(checked)?;
   let mut ticket_err:Option<Error>=None;
   let outcome={
    let frame=&mut *self.frame;
    let func_kinds=&frame.machine.as_ref().expect("active async segment").function.kinds;
    let result_shape_ref=dest.and_then(|d|func_kinds.get(d.0));
    let mut invocation=frame.invocation;
    let mut ordinal=frame.ordinal;
    let code_ver=frame.code.version;
    let code_rel=frame.code.release_id;
    let mut alloc_ticket=||->Option<AwaitTicket>{
     if invocation==0{
      match fresh_invocation(){
       Ok(inv)=>invocation=inv,
       Err(e)=>{ticket_err=Some(e);return None;}
      }
     }
     let Some(next)=ordinal.checked_add(1) else{
      ticket_err=Some(Error::TicketExhausted);
      return None;
     };
     ordinal=next;
     Some(AwaitTicket{invocation,ordinal:next,version:code_ver,release:code_rel})
    };
    let res=host.proc_op_inline_fast(fast_op,name,values_slice,result_shape_ref,&mut alloc_ticket);
    frame.invocation=invocation;
    frame.ordinal=ordinal;
    res
   };
   if let Some(err)=ticket_err{
    return self.budget(Err(err));
   }
   match outcome?{
    ProcInlineOutcome::Ready(reply)=>{
     let machine=self.machine();
     if let (Some(d),Some(val))=(dest,reply){
      machine.store(d,val)?;
     }
     machine.cursor.next_op+=1;
     return Ok(true);
    }
    ProcInlineOutcome::Parked{ticket}=>{
     self.frame.fast_stackless_wait=Some((ticket,dest));
     return Ok(false);
    }
    ProcInlineOutcome::Fallback{ticket}=>{
     let shape_arc=dest.and_then(|d|self.frame.machine.as_ref()?.function.kinds.get(d.0).cloned()).map(Arc::new);
     let arguments=values_slice.iter_mut().map(|v|std::mem::replace(v,Value::None)).collect();
     self.frame.request=Some(AwaitRequest{ticket,callee:name.to_owned(),arguments,result_shape:shape_arc.clone()});
     self.frame.waiting=Some(Waiting{
      ticket,carry:Vec::new(),result:shape_arc,bind_result:dest.is_some(),next:self.frame.segment,
      inline_dest:dest,inline_unit:dest.is_none(),table_point:false,retry_after_load:false,
      fast_tcp_read:false,fast_tcp_write:false,inline_callee:Some(name.to_owned()),
     });
     return Ok(false);
    }
   }
  }
  let values=values_slice.iter_mut().map(|v|std::mem::replace(v,Value::None)).collect();
  if let Some(d)=dest{
   self.suspend_inline(name,values,d)?;
  }else{
   self.suspend_inline_unit(name,values)?;
  }
  Ok(false)
 }
 fn direct_sleep_ms(&mut self,name:&str,args:&[nested::Reg])->Result<bool,Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  let [ms_reg]=args else{
   return Err(Fault::InvalidValue("sleep_ms expects u64".into()));
  };
  let ms={
   let machine=self.frame.machine.as_ref().expect("active async segment");
   let Value::U64(ms)=*machine.read_ref(*ms_reg)? else{
    return Err(Fault::InvalidValue("sleep_ms expects u64".into()));
   };
   ms
  };
  if ms==0{
   let checked=self.frame.check_control();
   self.budget(checked)?;
   self.machine().cursor.next_op+=1;
   return Ok(true);
  }
  self.suspend_inline_unit(name,vec![Value::U64(ms)])?;
  Ok(false)
 }
 fn direct_call(&mut self,name:&str,args:&[nested::Reg],dest:nested::Reg)->Result<bool,Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  let values=if let Some(host)=self.send_host{
   let Some((&receiver_reg,payload_regs))=args.split_first() else{
    return Err(Fault::InvalidValue("call needs ActorRef".into()));
   };
   let machine=self.frame.machine.as_ref().expect("active async segment");
   let receiver=machine.read_ref(receiver_reg)?;
   let mut payload=DirectArgs::read_from(machine,payload_regs)?;
   match host.call_inline(name,receiver,&mut payload,&self.frame.options)?{
    InlineOpOutcome::Done(reply)=>{
     let machine=self.machine();
     if let Some(val)=reply{machine.write(dest,val)?;}
     machine.cursor.next_op+=1;
     return Ok(true);
    }
    InlineOpOutcome::Suspend=>payload.into_request(receiver.clone())
   }
  }else{
   let machine=self.frame.machine.as_ref().expect("active async segment");
   args.iter().map(|&reg|machine.read(reg)).collect::<Result<Vec<_>,_>>()?
  };
  self.suspend_inline(name,values,dest)?;
  Ok(false)
 }
 fn direct_request(&mut self,name:&str,args:&[nested::Reg],dest:nested::Reg)->Result<bool,Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  // Borrow the caller's ActorRef. Only payload values cross custody, and
  // a complete inline request never needs a Vec containing the receiver.
  let values=if let Some(host)=self.send_host{
   let Some((&receiver_reg,payload_regs))=args.split_first() else{
    return Err(Fault::InvalidValue("request needs ActorRef".into()));
   };
   let machine=self.frame.machine.as_ref().expect("active async segment");
   let receiver=machine.read_ref(receiver_reg)?;
   if let [arg_reg]=payload_regs{
    let arg=machine.read_ref(*arg_reg)?;
    match host.request_inline_one(name,receiver,arg,&self.frame.options)?{
     InlineOpOutcome::Done(reply)=>{
      let machine=self.machine();
      if let Some(val)=reply{machine.write(dest,val)?;}
      machine.cursor.next_op+=1;
      return Ok(true);
     }
     InlineOpOutcome::Suspend=>vec![receiver.clone(),arg.clone()],
    }
   }else{
    let mut payload=DirectArgs::read_from(machine,payload_regs)?;
    match host.request_inline(name,receiver,&mut payload,&self.frame.options)?{
     InlineOpOutcome::Done(reply)=>{
      let machine=self.machine();
      if let Some(val)=reply{machine.write(dest,val)?;}
      machine.cursor.next_op+=1;
      return Ok(true);
     }
     InlineOpOutcome::Suspend=>payload.into_request(receiver.clone())
    }
   }
  }else{
   let machine=self.frame.machine.as_ref().expect("active async segment");
   args.iter().map(|&reg|machine.read(reg)).collect::<Result<Vec<_>,_>>()?
  };
  self.suspend_inline(name,values,dest)?;
  Ok(false)
 }
 fn code_apply(&mut self,args:&[nested::Reg],dest:nested::Reg)->Result<u32,Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  if let Some(host)=self.send_host{
   if args.len()==3{
    let plan={
     let machine=self.frame.machine.as_ref().expect("active async segment");
     let a0=machine.read_ref(args[0])?;
     let a1=machine.read_ref(args[1])?;
     let a2=machine.read_ref(args[2])?;
     let result_shape=machine.function.kinds.get(dest.0);
     host.code_apply_prepare(&[a0,a1,a2],result_shape)
    };
    match plan{
     crate::scheduled_actor::code::DynamicApplyPlan::Call{module,target_id,args:call_args,return_adapter}=>{
      self.machine().begin_dynamic_call(&module,target_id,call_args,dest,return_adapter)?;
      return Ok(3); // SWITCHED
     }
     crate::scheduled_actor::code::DynamicApplyPlan::Immediate(outcome)=>{
      let val=match outcome{
       Ok(v)=>Value::Ok(Box::new(v)),
       Err(msg)=>Value::Err(Box::new(Value::Text(msg))),
      };
      let machine=self.machine();
      machine.write(dest,val)?;
      machine.cursor.next_op+=1;
      return Ok(0);
     }
     crate::scheduled_actor::code::DynamicApplyPlan::LoadNeeded=>{
      let module_val={
       let machine=self.frame.machine.as_ref().expect("active async segment");
       machine.read(args[0])?
      };
      self.suspend_inline_code_load(module_val,dest)?;
      return Ok(2); // AWAIT
     }
    }
   }
  }
  let values={
   let machine=self.frame.machine.as_ref().expect("active async segment");
   args.iter().map(|&reg|machine.read(reg)).collect::<Result<Vec<_>,_>>()?
  };
  self.suspend_inline(nested::CODE_APPLY,values,dest)?;
  Ok(2) // AWAIT
 }
 fn direct_receive(&mut self,name:&str,args:&[nested::Reg],dest:nested::Reg)->Result<bool,Fault>{
  let result=self.frame.charge(1);
  self.budget(result)?;
  self.frame.stats.steps=self.frame.stats.steps.saturating_add(1);
  // Successful selective receive inspects two registers directly. Build
  // the owned argument vector only when the operation actually suspends.
  if let Some(host)=self.send_host{
   let [reference,timeout]=args else{
    return Err(Fault::InvalidValue("receive requires Ref and timeout".into()));
   };
   let machine=self.frame.machine.as_ref().expect("active async segment");
   let outcome=host.receive_inline(name,machine.read_ref(*reference)?,machine.read_ref(*timeout)?,&self.frame.options)?;
   if let InlineOpOutcome::Done(reply)=outcome{
    let machine=self.machine();
    if let Some(val)=reply{machine.write(dest,val)?;}
    machine.cursor.next_op+=1;
    return Ok(true);
   }
  }
  let values={
   let machine=self.frame.machine.as_ref().expect("active async segment");
   args.iter().map(|&reg|machine.read(reg)).collect::<Result<Vec<_>,_>>()?
  };
  self.suspend_inline(name,values,dest)?;
  Ok(false)
 }
 fn call(&mut self,name:&str,args:&[nested::Reg],dest:Option<nested::Reg>,budget:u32)->Result<Option<u32>,Fault>{
  if dest.is_none()&&is_print(name){
   let result=self.frame.capture_print(name,args);self.budget(result)?;
   self.machine().cursor.next_op+=1;
   self.after()?;
   return Ok(None);
  }else if name==nested::STACKTRACE{
   if !args.is_empty(){return self.budget(Err(Error::Plan("std::debug::stacktrace expects no arguments".into())));}
   if let Some(dest)=dest{
    let trace=format_stacktrace(&self.frame.diagnostic_stack());
    self.machine().write(dest,Value::Text(trace))?;
   }
   self.machine().cursor.next_op+=1;
   self.after()?;
   return Ok(None);
  }else if let Some((module,function))=crate::nif::parse_nif_callee(name){
   let ancestors=self.frame.ancestor_bytes();let ancestors=self.budget(ancestors)?;
   let available=self.frame.options.max_memory_bytes
    .saturating_sub(ancestors).saturating_sub(self.machine().managed_memory_bytes()?);
   match self.machine().call_nif(module,function,args,dest,available){
    Err(Fault::MemoryExceeded)=>return self.budget(Err(Error::MemoryExceeded)),
    result=>result?,
   }
   self.after()?;
   return Ok(None);
  }
  #[cfg(test)]
  let allow_native=!self.frame.strict_audit && !self.frame.trace_terminal && !self.frame.generic_jit_only;
  #[cfg(not(test))]
  let allow_native=!self.frame.strict_audit && !self.frame.trace_terminal;
  if allow_native && budget>0 && !self.frame.machine.as_ref().is_some_and(|m|m.in_dynamic_module()) {
   let helper_jit=self.frame.executable.as_ref()
    .and_then(|exe|exe.helper_jits.get(self.frame.plan.name()))
    .cloned();
   if let Some((meta,compiled_arc))=helper_jit.as_deref().and_then(|hj|hj.compiled_arc(name)) {
    let compiled=&*compiled_arc;
    let kind=meta.kind;
    let side_effectful=kind==HelperKind::TablePoint;
    let non_replayable=meta.has_print || side_effectful;
    let can_fiber=budget>=64;
    let host_ok = (kind == HelperKind::Pure || self.send_host.is_some())
     && (!side_effectful || meta.acyclic || can_fiber);
    if host_ok && self.frame.check_control().is_ok() {
     let machine=self.frame.machine.as_ref().expect("active async segment");
     let base_depth=self.frame.parents.len()+machine.call_depth();
     let max_mem=self.frame.options.max_memory_bytes;
     let base_mem=machine.managed_memory_bytes().ok()
      .and_then(|m|self.frame.ancestor_bytes().ok().and_then(|a|m.checked_add(a)));
     if let (Some(avail_depth),Some(base_mem))=(
      self.frame.options.max_depth.checked_sub(base_depth).filter(|&d|d>0),
      base_mem,
     ) {
      if let Some(avail_mem)=max_mem.checked_sub(base_mem).filter(|&m|m>0) {
       let mut arg_vals=Vec::with_capacity(args.len());
       let mut args_ok=true;
       for &reg in args{
        match machine.read(reg){
         Ok(v)=>arg_vals.push(v),
         Err(_)=>{args_ok=false;break;}
        }
       }
       if args_ok {
        let jit_opts=crate::eval::Options{
         max_depth:avail_depth,
         max_memory_bytes:avail_mem,
         max_output_bytes:self.frame.options.available_output(self.frame.output_used),
         cancel:self.frame.options.cancel.clone(),
         deadline:self.frame.options.deadline,
        };
        if can_fiber && !meta.acyclic {
         if let Ok(session)=crate::cranelift_jit::fiber::NativeFiberSession::start(
          Arc::clone(&compiled_arc),name.to_owned(),arg_vals,jit_opts,false,
         ){
          self.frame.native_fiber=Some(Box::new(ActiveNativeFiber{
           session,kind,base_depth,base_mem,helper_dest:Some(dest),pending_io_reply:crate::cranelift_jit::fiber::FiberIoReply::None,
          }));
          return Ok(None);
         }
        }else{
        let quantum_limit=(!side_effectful).then_some(u64::from(budget));
        let host_arg = if kind == HelperKind::Pure { None } else { self.send_host };
        let outcome=compiled.run_with_host(name,&arg_vals,&jit_opts,host_arg,false,quantum_limit,||crate::eval::Outcome{
         reply:None,output:Vec::new(),stats:crate::eval::Stats::default(),
         error:Some(crate::eval::Error::InvalidPlan("stackless fallback".into())),
        });
        if let Some(outcome)=outcome{
         let Some(err_val) = outcome.error else {
          let fuel_used=outcome.stats.fuel_used;
          {
           let out_res=self.frame.merge_jit_output(&outcome.output);
           self.budget(out_res)?;
           self.frame.stats.fuel_used=self.frame.stats.fuel_used.saturating_add(fuel_used);
           self.frame.stats.steps=self.frame.stats.steps.saturating_add(fuel_used);
           self.frame.stats.max_depth=self.frame.stats.max_depth.max(base_depth.saturating_add(outcome.stats.max_depth));
           self.frame.stats.peak_memory_bytes=self.frame.stats.peak_memory_bytes.max(base_mem.saturating_add(outcome.stats.peak_memory_bytes));
           self.frame.stats.backend="cranelift-jit";
           self.frame.stats.jit_frames="native-stack";
           let machine=self.machine();
           match (dest,outcome.reply){
            (Some(reg),Some(val))=>{machine.store(reg,val)?;},
            (None,None)=>{},
            _=>return Err(Fault::InvalidPlan("JIT helper return mismatch".into())),
           }
           machine.cursor.next_op+=1;
           self.after()?;
           return Ok(Some(fuel_used.min(u64::from(u32::MAX)) as u32));
          }
         };
         if non_replayable{
          let _=self.frame.merge_jit_output(&outcome.output);
          if matches!(err_val,crate::eval::Error::OutputExceeded){
           self.frame.options.fail_output_exceeded();
          }
          // Never replay a side-effectful helper after it started executing.
          let fuel_used=outcome.stats.fuel_used;
          let _=self.frame.charge(fuel_used);
          let err=match err_val{
           crate::eval::Error::DepthExceeded=>Error::DepthExceeded,
           crate::eval::Error::MemoryExceeded=>Error::MemoryExceeded,
           crate::eval::Error::OutputExceeded=>Error::OutputExceeded,
           crate::eval::Error::Cancelled=>Error::Cancelled,
           crate::eval::Error::DeadlineExceeded=>Error::DeadlineExceeded,
           crate::eval::Error::ShutdownTimeout=>Error::DeadlineExceeded,
           crate::eval::Error::Runtime(fault)=>Error::Machine(fault),
           crate::eval::Error::InvalidValue(m)=>Error::Machine(Fault::InvalidValue(m)),
           crate::eval::Error::InvalidPlan(m)=>Error::Plan(m),
          };
          return self.budget(Err(err));
         }
        }
        }
       }
      }
     }
    }
   }
  }
  self.machine().begin_call(name,args,dest)?;
  self.after()?;
  Ok(None)
 }
 fn returning(&mut self,reply:Option<nested::Reg>,captures:Option<&[nested::Reg]>)->Result<Option<crate::Completed>,Fault>{
  if captures.is_some(){return Err(Fault::InvalidPlan("Actor capture in ordinary async segment".into()));}
  let value=reply.map(|r|self.machine().take_return(r)).transpose()?;
  let result=self.machine().return_ordinary(value)?;
  if result.is_none(){self.after()?;}
  Ok(result)
 }
}
