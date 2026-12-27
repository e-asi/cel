//! Generation-tagged I/O operation and pinned buffer lifecycle.
//! Abstract protocol only: OS-specific IOCP/epoll submission is pending.
//! Cancellation requests NEVER free an in-flight buffer until completion.
use std::collections::VecDeque;
use std::panic::{catch_unwind,AssertUnwindSafe};
use std::sync::{Arc,Condvar,Mutex,MutexGuard};
use std::time::{Duration,Instant};
use cel_lifecycle::{ImagePin,PinnedResource,RetainReason};
/// Guest callback destructors may throw a SECOND panic while releasing
/// the first unwind payload. Confine both levels to the I/O boundary.
fn discard_untrusted<T>(value:T){
 if let Err(payload)=catch_unwind(AssertUnwindSafe(||drop(value))){
  let _=catch_unwind(AssertUnwindSafe(||drop(payload)));
 }
}
#[cfg(windows)]
pub mod windows_iocp;
#[cfg(windows)]
pub mod windows_acceptex;
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct OpToken{pub slot:u64,pub generation:u64}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum OpError{
 Capacity,InvalidToken,Stale,NotReady,Busy,InvalidPinReason,
 CallbackPanicked,WrongPhase,Cancelled,CompletionPending,Closed,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum IoResult{Bytes(usize),Cancelled,Failed(i32)}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Completion{pub result:IoResult,pub cancel_requested:bool}
/// The OS has finished with the operation's original buffer, but a
/// guest-native completion callback may still execute code from that image.
/// Keep the exact old image pinned until callback/result destruction.
pub struct ConfirmedCompletion{
 pub outcome:Completion,
 callback_pin:ImagePin,
}
impl ConfirmedCompletion{
 pub fn image_version(&self)->u64{self.callback_pin.code().version}
 pub fn image_release_id(&self)->[u8;32]{self.callback_pin.code().release_id}
 /// Map completion into a guest-owned result. The result is pinned as
 /// well: returning a native callback/pointer wrapper cannot release
 /// its original code image until the returned resource is dropped.
 pub fn dispatch<R>(
  self,invoke:impl FnOnce(Completion)->R
 )->Result<PinnedResource<R>,OpError>{
  let ConfirmedCompletion{outcome,callback_pin}=self;
  let result=catch_unwind(AssertUnwindSafe(||invoke(outcome)));
  match result{
   Ok(value)=>Ok(PinnedResource::new(value,callback_pin)),
   Err(payload)=>{
    // Keep the native code pin alive until even the nested panic
    // destructor has been disposed.
    discard_untrusted(payload);
    discard_untrusted(callback_pin);
    Err(OpError::CallbackPanicked)
   }
  }
 }
}
/// Legacy Mio synchronous nonblocking writes and strict kernel-async
/// operations have DIFFERENT lifetime rules. An async operation must
/// be armed BEFORE its OS submission, and freed only on final OS ack.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum Phase{Synchronous,Prepared,Armed}
#[derive(Clone,Copy)]
enum Finish{Synchronous,Rejected,Unsubmitted,Confirmed}
struct Slot{
 generation:u64,
 buffer:Option<Arc<[u8]>>,
 code_pin:Option<ImagePin>,
 cancel_requested:bool,
 inspections:usize,
 phase:Phase,
 // Final OS acknowledgement stays here until all short leases end.
 pending_completion:Option<Completion>,
 // Recv buffer memory is owned by the separate pinned OS context.
 // The OperationTable never aliases kernel-writable bytes through Arc.
 receive_capacity:Option<usize>,
}
use std::sync::atomic::{AtomicBool,AtomicU32,AtomicUsize,Ordering};

struct ShardTable{
 slots:Vec<Slot>,free:Vec<usize>,ready:VecDeque<OpToken>,stopped:bool,
}

#[repr(align(64))]
struct AlignedOpShard(Mutex<ShardTable>);

/// An independent stable, immutable allocation owned by the OS
/// submission context until the final completion packet. Its Arc is
/// separate from any short synchronous BufferLease.
pub struct KernelBuffer{bytes:Arc<[u8]>}
impl KernelBuffer{
 pub fn as_ptr(&self)->*const u8{self.bytes.as_ptr()}
 pub fn len(&self)->usize{self.bytes.len()}
 pub fn is_empty(&self)->bool{self.bytes.is_empty()}
}

/// Sharded I/O OperationTable (#35): eliminates the single global `Mutex<Table>` by partitioning
/// slots across up to 32 `CachePadded` shards while preserving bounded slot reuse (`free_mask`)
/// and O(1) completion bitscan (`ready_mask`).
pub struct OperationTable{
 shards:Box<[AlignedOpShard]>,
 shard_bits:u32,
 shard_mask:usize,
 active:AtomicUsize,
 stopped:AtomicBool,
 free_mask:AtomicU32,
 ready_mask:AtomicU32,
 ready_signal:Mutex<u64>,
 ready_wake:Condvar,
 capacity:usize,
}
/// Shutdown only requests cancellation; outstanding OS operations
/// retain their buffers until authoritative completion.
#[derive(Debug,Default,PartialEq,Eq)]
pub struct ShutdownPending{
 pub prepared:Vec<OpToken>,
 pub armed:Vec<OpToken>,
 pub synchronous:Vec<OpToken>,
}
/// Consistent management-thread snapshot under the OperationTable mutex.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct OperationStats{
 pub total:usize,
 pub prepared:usize,
 pub armed_waiting_kernel:usize,
 pub deferred_by_inspections:usize,
 pub ready:usize,
 pub synchronous:usize,
 pub stopped:bool,
}
/// Stable, immutable native I/O data and exact pinned CodeImage retained
/// until a synchronous nonblocking syscall returns.
struct BufferLease<'a>{
 table:&'a OperationTable,
 token:OpToken,
 bytes:Arc<[u8]>,
 // Held ONLY for its Drop pin: it must outlive the synchronous syscall
 // and must be destroyed AFTER the table mutex is released, which is why
 // it stays the last field. Never read directly.
 #[allow(dead_code)]
 image:Option<ImagePin>,
}
impl Drop for BufferLease<'_>{
 fn drop(&mut self){
  let Some((s_idx,local_idx))=self.table.decode_slot(self.token.slot) else{return;};
  let notify={
   let mut shard=lock(&self.table.shards[s_idx].0);
   if let Ok(slot)=OperationTable::get_in_shard(&mut shard,local_idx,self.token.generation){
    debug_assert!(slot.inspections>0);
    slot.inspections-=1;
    if slot.inspections==0&&slot.pending_completion.is_some(){
     shard.ready.push_back(self.token);
     self.table.ready_mask.fetch_or(1u32<<s_idx,Ordering::Release);
     true
    }else{false}
   }else{false}
  };
  if notify{
   self.table.notify_ready_one();
  }
  // The mutex is dropped before the ImagePin field is destroyed.
 }
}
fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|poisoned|poisoned.into_inner())
}
#[inline]
fn thread_shard_hint(mask:usize)->usize{
 thread_local!{
  static HINT:usize={
   static NEXT:AtomicUsize=AtomicUsize::new(0);
   NEXT.fetch_add(1,Ordering::Relaxed)
  };
 }
 HINT.try_with(|&h|h&mask).unwrap_or(0)
}

impl OperationTable{
 pub fn new(capacity:usize)->Self{
  let shard_count=if capacity<=4{1}else{(capacity/2).next_power_of_two().clamp(1,32)};
  let shard_bits=shard_count.trailing_zeros();
  let shards=(0..shard_count).map(|_|AlignedOpShard(Mutex::new(ShardTable{
   slots:Vec::new(),free:Vec::new(),ready:VecDeque::new(),stopped:false,
  }))).collect::<Vec<_>>().into_boxed_slice();
  Self{
   shards,
   shard_bits,
   shard_mask:shard_count-1,
   active:AtomicUsize::new(0),
   stopped:AtomicBool::new(false),
   free_mask:AtomicU32::new(0),
   ready_mask:AtomicU32::new(0),
   ready_signal:Mutex::new(0),
   ready_wake:Condvar::new(),
   capacity,
  }
 }

 #[inline(always)]
 fn encode_slot(&self,shard_idx:usize,local_idx:usize)->u64{
  ((local_idx as u64)<<self.shard_bits)|(shard_idx as u64)
 }

 #[inline(always)]
 fn decode_slot(&self,raw_slot:u64)->Option<(usize,usize)>{
  let s_idx=(raw_slot as usize)&self.shard_mask;
  if s_idx>=self.shards.len(){return None;}
  let local_idx=usize::try_from(raw_slot>>self.shard_bits).ok()?;
  Some((s_idx,local_idx))
 }

 #[inline]
 fn notify_ready_one(&self){
  let mut epoch=lock(&self.ready_signal);
  *epoch=epoch.wrapping_add(1);
  self.ready_wake.notify_one();
 }
 /// Caller must arrange actual OS submission after acquiring this token.
 /// On a failed submission, call complete(token, Failed(...)) immediately.
 pub fn begin(&self,bytes:Vec<u8>)->Result<OpToken,OpError>{
  self.begin_internal(bytes,None,Phase::Synchronous,None)
 }
 /// A native OS operation retains its exact CodeImage through the final
 /// completion. A cancellation REQUEST only marks the token; it does not
 /// free the buffer nor this pin until complete() confirms OS completion.
 pub fn begin_pinned(&self,bytes:Vec<u8>,pin:ImagePin)->Result<OpToken,OpError>{
  if pin.reason()!=RetainReason::NativeIo{return Err(OpError::InvalidPinReason);}
  self.begin_internal(bytes,Some(pin),Phase::Synchronous,None)
 }
 /// Reserve an OS-async operation with its native CodeImage and stable
 /// buffer, without yet handing ownership to the kernel. A failed
 /// submission must use abort_unsubmitted() or submission_rejected().
 pub fn begin_async_pinned(&self,bytes:Vec<u8>,pin:ImagePin)->Result<OpToken,OpError>{
  if pin.reason()!=RetainReason::NativeIo{return Err(OpError::InvalidPinReason);}
  self.begin_internal(bytes,Some(pin),Phase::Prepared,None)
 }
 /// Reserve a kernel-writable receive operation without copying or
 /// aliasing the mutable WSABUF into an immutable Arc<[u8]>.
 /// Its actual receive allocation lives in the OS completion context.
 pub fn begin_async_receive_pinned(
  &self,capacity:usize,pin:ImagePin
 )->Result<OpToken,OpError>{
  if pin.reason()!=RetainReason::NativeIo{return Err(OpError::InvalidPinReason);}
  if capacity==0||capacity>u32::MAX as usize{return Err(OpError::Capacity);}
  self.begin_internal(Vec::new(),Some(pin),Phase::Prepared,Some(capacity))
 }
 fn begin_internal(
  &self,bytes:Vec<u8>,pin:Option<ImagePin>,phase:Phase,
  receive_capacity:Option<usize>
 )->Result<OpToken,OpError>{
  if self.stopped.load(Ordering::Acquire){return Err(OpError::Closed);}
  let mut cur=self.active.load(Ordering::Acquire);
  loop{
   if cur>=self.capacity{return Err(OpError::Capacity);}
   match self.active.compare_exchange_weak(cur,cur+1,Ordering::AcqRel,Ordering::Acquire){
    Ok(_)=>break,
    Err(actual)=>cur=actual,
   }
  }
  let buffer:Arc<[u8]>=Arc::from(bytes.into_boxed_slice());
  let home=thread_shard_hint(self.shard_mask);
  let fm=self.free_mask.load(Ordering::Acquire);
  let s_idx=if (fm&(1u32<<home))!=0{
   home
  }else if fm!=0{
   (fm.trailing_zeros() as usize).min(self.shards.len()-1)
  }else{
   home
  };
  let mut shard=lock(&self.shards[s_idx].0);
  if shard.stopped||self.stopped.load(Ordering::Acquire){
   drop(shard);
   self.active.fetch_sub(1,Ordering::AcqRel);
   return Err(OpError::Closed);
  }
  let (local_slot,generation)=if let Some(&slot)=shard.free.last(){
   let Some(next)=shard.slots[slot].generation.checked_add(1) else{
    drop(shard);
    self.active.fetch_sub(1,Ordering::AcqRel);
    return Err(OpError::Capacity);
   };
   shard.free.pop();
   if shard.free.is_empty(){
    self.free_mask.fetch_and(!(1u32<<s_idx),Ordering::Release);
   }
   let entry=&mut shard.slots[slot];
   entry.generation=next;
   entry.buffer=Some(buffer);
   entry.code_pin=pin;
   entry.cancel_requested=false;
   entry.inspections=0;
   entry.phase=phase;
   entry.pending_completion=None;
   entry.receive_capacity=receive_capacity;
   (slot,next)
  }else{
   let slot=shard.slots.len();
   shard.slots.push(Slot{
    generation:1,buffer:Some(buffer),code_pin:pin,
    cancel_requested:false,inspections:0,phase,pending_completion:None,
    receive_capacity
   });
   (slot,1)
  };
  Ok(OpToken{slot:self.encode_slot(s_idx,local_slot),generation})
 }
 fn get_in_shard(shard:&mut ShardTable,local_idx:usize,generation:u64)->Result<&mut Slot,OpError>{
  let slot=shard.slots.get_mut(local_idx).ok_or(OpError::InvalidToken)?;
  if slot.generation!=generation{return Err(OpError::Stale);}
  if slot.buffer.is_none(){return Err(OpError::NotReady);}
  Ok(slot)
 }
 /// Arm immediately BEFORE calling the OS asynchronous submission API.
 /// The backend must be prepared for a completion arriving before the OS
 /// submit call returns. A rejected submit must call submission_rejected()
 /// only when the OS guarantees no outstanding reference to the buffer.
 pub fn arm_async(&self,token:OpToken)->Result<(),OpError>{
  let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
  let mut shard=lock(&self.shards[s_idx].0);
  if shard.stopped||self.stopped.load(Ordering::Acquire){return Err(OpError::Closed);}
  let entry=Self::get_in_shard(&mut shard,local_idx,token.generation)?;
  if entry.phase!=Phase::Prepared{return Err(OpError::WrongPhase);}
  if entry.cancel_requested{return Err(OpError::Cancelled);}
  entry.phase=Phase::Armed;
  Ok(())
 }
 /// Obtain a stable, Arc-owned view of the ARMED buffer for a
 /// native kernel submission. The OS driver must keep KernelBuffer
 /// in the heap-stable OVERLAPPED context until the final completion;
 /// this method never lends a stack-scoped slice to the kernel.
 pub fn retain_kernel_buffer(&self,token:OpToken)->Result<KernelBuffer,OpError>{
  let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
  let mut shard=lock(&self.shards[s_idx].0);
  let entry=Self::get_in_shard(&mut shard,local_idx,token.generation)?;
  if entry.phase!=Phase::Armed{return Err(OpError::WrongPhase);}
  if entry.receive_capacity.is_some(){return Err(OpError::WrongPhase);}
  if entry.pending_completion.is_some(){return Err(OpError::CompletionPending);}
  Ok(KernelBuffer{
   bytes:Arc::clone(entry.buffer.as_ref().expect("active buffer"))
  })
 }
 /// Cancel is only an intent, even for a PREPARED operation. The caller
 /// must still release a never-submitted token explicitly.
 pub fn cancel(&self,token:OpToken)->Result<bool,OpError>{
  let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
  let mut shard=lock(&self.shards[s_idx].0);
  let entry=Self::get_in_shard(&mut shard,local_idx,token.generation)?;
  if entry.pending_completion.is_some(){return Err(OpError::CompletionPending);}
  let first=!entry.cancel_requested;
  entry.cancel_requested=true;
  Ok(first)
 }
 pub fn cancelled(&self,token:OpToken)->Result<bool,OpError>{
  let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
  let mut shard=lock(&self.shards[s_idx].0);
  Ok(Self::get_in_shard(&mut shard,local_idx,token.generation)?.cancel_requested)
 }
 pub fn with_buffer<R>(
  &self,token:OpToken,inspect:impl FnOnce(&[u8])->R
 )->Result<R,OpError>{
  let lease={
   let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
   let mut shard=lock(&self.shards[s_idx].0);
   let stopped=shard.stopped||self.stopped.load(Ordering::Acquire);
   let entry=Self::get_in_shard(&mut shard,local_idx,token.generation)?;
   if stopped&&entry.phase==Phase::Prepared{return Err(OpError::Closed);}
   if entry.receive_capacity.is_some(){return Err(OpError::WrongPhase);}
   if entry.pending_completion.is_some(){return Err(OpError::CompletionPending);}
   let next=entry.inspections.checked_add(1).ok_or(OpError::Capacity)?;
   let lease=BufferLease{
    table:self,token,
    bytes:Arc::clone(entry.buffer.as_ref().ok_or(OpError::NotReady)?),
    image:entry.code_pin.clone(),
   };
   entry.inspections=next;
   lease
  };
  // No table mutex is held during the callback. A panic payload
  // can itself own native destructor glue; destroy the payload while
  // this lease still owns its precise CodeImage pin, not after unwind
  // has already dropped the final image reference.
  let result=catch_unwind(AssertUnwindSafe(||inspect(&lease.bytes)));
  match result{
   Ok(value)=>{drop(lease);Ok(value)}
   Err(payload)=>{
    discard_untrusted(payload);
    discard_untrusted(lease);
    Err(OpError::CallbackPanicked)
   }
  }
 }
 /// Variant for callbacks that return guest/native-owned resources,
 /// including closures or copied native entry points. Unlike the
 /// generic with_buffer (for ordinary POD/scalar syscall results),
 /// its returned value retains the old CodeImage until its Drop.
 /// A token without a NativeIo residency guard is rejected.
 pub fn with_buffer_pinned<R>(
  &self,token:OpToken,inspect:impl FnOnce(&[u8])->R
 )->Result<PinnedResource<R>,OpError>{
  let pin={
   let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
   let mut shard=lock(&self.shards[s_idx].0);
   let entry=Self::get_in_shard(&mut shard,local_idx,token.generation)?;
   if entry.pending_completion.is_some(){return Err(OpError::CompletionPending);}
   entry.code_pin.clone().ok_or(OpError::InvalidPinReason)?
  };
  let result=self.with_buffer(token,inspect)?;
  Ok(PinnedResource::new(result,pin))
 }
 /// Only a confirmed OS completion may reclaim the buffer.
 /// Duplicate, late, or recycled-slot completions are rejected.
 /// Complete a legacy short synchronous nonblocking I/O operation.
 /// This method intentionally REJECTS every strict kernel-async token.
 pub fn complete(&self,token:OpToken,result:IoResult)->Result<Completion,OpError>{
  let (done,pin)=self.finish(token,result,Finish::Synchronous)?;
  drop(pin);
  Ok(done)
 }
 /// Release a strict async operation which was NEVER armed or sent.
 /// Cancellation alone never releases its image or buffer.
 pub fn abort_unsubmitted(&self,token:OpToken,result:IoResult)
 ->Result<Completion,OpError>{
  let (done,pin)=self.finish(token,result,Finish::Unsubmitted)?;
  drop(pin);
  Ok(done)
 }
 /// A kernel submit which was armed but SYNCHRONOUSLY REJECTED and
 /// guaranteed no outstanding kernel use. Never call for Pending/IOCP.
 ///
 /// # Safety
 /// The OS must have definitively rejected this exact armed request,
 /// and no kernel callback/completion can still reference its buffer.
 /// An unsafe caller violating this rule can create use-after-free.
 pub unsafe fn submission_rejected(&self,token:OpToken,result:IoResult)
 ->Result<Completion,OpError>{
  let (done,pin)=self.finish(token,result,Finish::Rejected)?;
  drop(pin);
  Ok(done)
 }
 /// Only a definitive OS final completion can reclaim an ARMED buffer.
 /// The returned capability changes NativeIo residency to Callback.
 ///
 /// # Safety
 /// The backend must have observed the kernel's FINAL completion for
 /// this exact token and generation. A cancellation request, timeout,
 /// or initial submit success alone does NOT grant that guarantee.
 /// The backend must ensure there is no further kernel access to
 /// this buffer and cannot issue this completion notification twice.
 pub unsafe fn complete_async(&self,token:OpToken,result:IoResult)
 ->Result<ConfirmedCompletion,OpError>{
  let (outcome,pin)=self.finish(token,result,Finish::Confirmed)?;
  let pin=pin.expect("strict kernel async operation has a NativeIo image pin");
  let callback_pin=pin.reclassify(RetainReason::Callback);
  drop(pin);
  Ok(ConfirmedCompletion{outcome,callback_pin})
 }
 fn finish(&self,token:OpToken,result:IoResult,how:Finish)
 ->Result<(Completion,Option<ImagePin>),OpError>{
  let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
  let (cancelled,pin)={
   let mut shard=lock(&self.shards[s_idx].0);
   let entry=Self::get_in_shard(&mut shard,local_idx,token.generation)?;
   if entry.pending_completion.is_some(){return Err(OpError::CompletionPending);}
   match (entry.phase,how){
    (Phase::Synchronous,Finish::Synchronous)|
    (Phase::Prepared,Finish::Unsubmitted)|
    (Phase::Armed,Finish::Rejected)|
    (Phase::Armed,Finish::Confirmed)=>{},
    _=>return Err(OpError::WrongPhase),
   }
   if entry.inspections!=0{return Err(OpError::Busy);}
   if matches!(how,Finish::Rejected|Finish::Unsubmitted)&&
    matches!(result,IoResult::Bytes(_)){
    return Err(OpError::WrongPhase);
   }
   if let IoResult::Bytes(count)=result{
    let max=entry.receive_capacity.unwrap_or(
     entry.buffer.as_ref().ok_or(OpError::NotReady)?.len()
    );
    if count>max{return Err(OpError::InvalidToken);}
   }
   let cancelled=entry.cancel_requested;
   let pin=entry.code_pin.take();
   entry.buffer=None;
   shard.free.push(local_idx);
   self.free_mask.fetch_or(1u32<<s_idx,Ordering::Release);
   self.active.fetch_sub(1,Ordering::AcqRel);
   (cancelled,pin)
  };
  Ok((Completion{result,cancel_requested:cancelled},pin))
 }
 /// Store exactly one definitive kernel completion per armed slot.
 /// Unlike complete_async, this never discards a BUSY completion.
 ///
 /// # Safety
 /// The OS must have finished using the buffer for this token and
 /// generation. Timeouts, cancellation, or submission are insufficient.
 pub unsafe fn acknowledge_async(
  &self,token:OpToken,result:IoResult
 )->Result<(),OpError>{
  let (s_idx,local_idx)=self.decode_slot(token.slot).ok_or(OpError::InvalidToken)?;
  let ready={
   let mut shard=lock(&self.shards[s_idx].0);
   let entry=Self::get_in_shard(&mut shard,local_idx,token.generation)?;
   if entry.phase!=Phase::Armed{return Err(OpError::WrongPhase);}
   if entry.pending_completion.is_some(){return Err(OpError::CompletionPending);}
   if let IoResult::Bytes(n)=result{
    let max=entry.receive_capacity.unwrap_or(
     entry.buffer.as_ref().expect("live slot has buffer").len()
    );
    if n>max{return Err(OpError::InvalidToken);}
   }
   let cancelled=entry.cancel_requested;
   let ready=entry.inspections==0;
   entry.pending_completion=Some(Completion{result,cancel_requested:cancelled});
   if ready{
    shard.ready.push_back(token);
    self.ready_mask.fetch_or(1u32<<s_idx,Ordering::Release);
   }
   ready
  };
  if ready{
   self.notify_ready_one();
  }
  Ok(())
 }
 pub fn try_take_ready_async(&self)->Option<(OpToken,ConfirmedCompletion)>{
  let mut mask=self.ready_mask.load(Ordering::Acquire);
  while mask!=0{
   let s_idx=mask.trailing_zeros() as usize;
   let bit=1u32<<s_idx;
   mask&=!bit;
   if s_idx>=self.shards.len(){continue;}
   let taken={
    let mut shard=lock(&self.shards[s_idx].0);
    if let Some(token)=shard.ready.pop_front(){
     if shard.ready.is_empty(){
      self.ready_mask.fetch_and(!bit,Ordering::Release);
     }
     let (_,local_idx)=self.decode_slot(token.slot).expect("queued token index");
     let entry=Self::get_in_shard(&mut shard,local_idx,token.generation).expect("queued live generation");
     debug_assert_eq!(entry.inspections,0);
     let outcome=entry.pending_completion.take().expect("queued ack");
     let pin=entry.code_pin.take().expect("async native image pin");
     entry.buffer=None;
     shard.free.push(local_idx);
     self.free_mask.fetch_or(bit,Ordering::Release);
     self.active.fetch_sub(1,Ordering::AcqRel);
     Some((token,outcome,pin))
    }else{
     self.ready_mask.fetch_and(!bit,Ordering::Release);
     None
    }
   };
   if let Some((token,outcome,pin))=taken{
    let callback_pin=pin.reclassify(RetainReason::Callback);
    drop(pin);
    return Some((token,ConfirmedCompletion{outcome,callback_pin}));
   }
  }
  None
 }
 pub fn wait_for_ready_signal(&self,timeout:Duration)->bool{
  if self.ready_mask.load(Ordering::Acquire)!=0{return true;}
  let guard=lock(&self.ready_signal);
  let (_guard,_)=self.ready_wake.wait_timeout_while(
   guard,timeout,|_|self.ready_mask.load(Ordering::Acquire)==0
  ).unwrap_or_else(|poisoned|poisoned.into_inner());
  self.ready_mask.load(Ordering::Acquire)!=0
 }
 pub fn wait_ready_async(
  &self,timeout:Duration
 )->Option<(OpToken,ConfirmedCompletion)>{
  let started=Instant::now();
  loop{
   if let Some(event)=self.try_take_ready_async(){return Some(event);}
   let guard=lock(&self.ready_signal);
   if self.ready_mask.load(Ordering::Acquire)!=0{
    drop(guard);
    continue;
   }
   let remaining=timeout.saturating_sub(started.elapsed());
   if remaining.is_zero(){return None;}
   let (_next,_)=self.ready_wake.wait_timeout(
    guard,remaining
   ).unwrap_or_else(|poisoned|poisoned.into_inner());
  }
 }
 pub fn shutdown(&self)->ShutdownPending{
  self.stopped.store(true,Ordering::Release);
  let mut pending=ShutdownPending::default();
  for (s_idx,s) in self.shards.iter().enumerate(){
   let mut shard=lock(&s.0);
   shard.stopped=true;
   for (local_idx,entry) in shard.slots.iter_mut().enumerate(){
    if entry.buffer.is_none(){continue;}
    let token=OpToken{slot:self.encode_slot(s_idx,local_idx),generation:entry.generation};
    if entry.pending_completion.is_none(){entry.cancel_requested=true;}
    match entry.phase{
     Phase::Synchronous=>pending.synchronous.push(token),
     Phase::Prepared=>pending.prepared.push(token),
     Phase::Armed=>pending.armed.push(token),
    }
   }
  }
  pending
 }
 pub fn abort_prepared_after_shutdown(
  &self
 )->Result<Vec<(OpToken,Completion)>,OpError>{
  if !self.stopped.load(Ordering::Acquire){return Err(OpError::WrongPhase);}
  let mut detached=Vec::new();
  for (s_idx,s) in self.shards.iter().enumerate(){
   let mut shard=lock(&s.0);
   if !shard.stopped{return Err(OpError::WrongPhase);}
   let mut shard_cleaned=Vec::new();
   for (local_idx,slot) in shard.slots.iter_mut().enumerate(){
    if slot.buffer.is_none()||slot.phase!=Phase::Prepared||slot.inspections!=0{continue;}
    let token=OpToken{slot:self.encode_slot(s_idx,local_idx),generation:slot.generation};
    let cancelled=slot.cancel_requested;
    let pin=slot.code_pin.take();
    slot.buffer=None;
    shard_cleaned.push((local_idx,token,Completion{
     result:IoResult::Cancelled,cancel_requested:cancelled
    },pin));
   }
   if !shard_cleaned.is_empty(){
    for (local_idx,_,_,_) in &shard_cleaned{shard.free.push(*local_idx);}
    self.free_mask.fetch_or(1u32<<s_idx,Ordering::Release);
    self.active.fetch_sub(shard_cleaned.len(),Ordering::AcqRel);
    detached.extend(shard_cleaned);
   }
  }
  let mut done=Vec::with_capacity(detached.len());
  for (_,token,result,pin) in detached{
   drop(pin);
   done.push((token,result));
  }
  Ok(done)
 }
 pub fn stats(&self)->OperationStats{
  let mut stats=OperationStats{
   stopped:self.stopped.load(Ordering::Acquire),..OperationStats::default()
  };
  for s in self.shards.iter(){
   let shard=lock(&s.0);
   stats.ready+=shard.ready.len();
   for slot in &shard.slots{
    if slot.buffer.is_none(){continue;}
    stats.total+=1;
    match slot.phase{
     Phase::Synchronous=>stats.synchronous+=1,
     Phase::Prepared=>stats.prepared+=1,
     Phase::Armed if slot.pending_completion.is_none()=>
      stats.armed_waiting_kernel+=1,
     Phase::Armed if slot.inspections!=0=>
      stats.deferred_by_inspections+=1,
     Phase::Armed=>{},
    }
   }
  }
  stats
 }
 #[inline]
 pub fn is_stopped(&self)->bool{self.stopped.load(Ordering::Acquire)}
 #[inline]
 pub fn active(&self)->usize{self.active.load(Ordering::Acquire)}
}
impl Drop for OperationTable{
 fn drop(&mut self){
  for s in self.shards.iter_mut(){
   let shard=s.0.get_mut().unwrap_or_else(|p|p.into_inner());
   for slot in &mut shard.slots{
    if slot.phase==Phase::Armed&&slot.buffer.is_some()&&
       slot.pending_completion.is_none(){
     if let Some(buffer)=slot.buffer.take(){std::mem::forget(buffer);}
     if let Some(pin)=slot.code_pin.take(){std::mem::forget(pin);}
    }
   }
  }
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn pinned_native_io_retains_code_until_os_completion(){
  use std::sync::Arc;
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::{ResidencyRegistry,RetainReason};
  let images=ResidencyRegistry::new();
  let id=[7u8;32];
  images.register(Arc::new(CodeImage::new(7,id,1,()))).unwrap();
  let table=OperationTable::new(1);
  let token=table.begin_pinned(vec![1,2,3],
   images.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  table.cancel(token).unwrap();
  assert_eq!(images.pins(id),Ok(1));
  assert!(!images.reclaim(id));
  table.complete(token,IoResult::Cancelled).unwrap();
  assert_eq!(images.pins(id),Ok(0));
  assert!(images.reclaim(id));
 }
 #[test]
 fn nonblocking_buffer_access_does_not_hold_global_table_lock(){
  let ops=OperationTable::new(1);
  let first=ops.begin(vec![7,8,9]).unwrap();
  let copied=ops.with_buffer(first,|bytes|{
   // Reentrancy must be deadlock-free AND completion must remain Busy.
   assert_eq!(ops.complete(first,IoResult::Bytes(3)),Err(OpError::Busy));
   bytes.to_vec()
  }).unwrap();
  assert_eq!(copied,vec![7,8,9]);
  assert_eq!(ops.complete(first,IoResult::Bytes(3)).unwrap().result,
   IoResult::Bytes(3));
  assert_eq!(ops.active(),0);
 }
 #[test]
 fn code_pin_survives_a_completion_race_during_buffer_use(){
  use std::sync::Arc;
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let release=[41u8;32];
  registry.register(Arc::new(CodeImage::new(41,release,1,()))).unwrap();
  let ops=OperationTable::new(1);
  let token=ops.begin_pinned(vec![1,2,3],
   registry.pin(release,RetainReason::NativeIo).unwrap()).unwrap();
  let byte=ops.with_buffer(token,|bytes|{
   assert_eq!(ops.complete(token,IoResult::Bytes(3)),Err(OpError::Busy));
   assert_eq!(registry.pins(release),Ok(2));
   assert!(!registry.reclaim(release));
   bytes[0]
  }).unwrap();
  assert_eq!(byte,1);
  assert_eq!(registry.pins(release),Ok(1));
  ops.complete(token,IoResult::Bytes(3)).unwrap();
  assert_eq!(registry.pins(release),Ok(0));
  assert!(registry.reclaim(release));
 }
 #[test]
 fn cancellation_does_not_free_buffer(){
  let ops=OperationTable::new(1);
  let first=ops.begin(vec![1,2,3]).unwrap();
  assert_eq!(ops.cancel(first),Ok(true));
  assert_eq!(ops.active(),1);
  assert_eq!(ops.with_buffer(first,|v|v.to_vec()),Ok(vec![1,2,3]));
  assert_eq!(ops.begin(vec![]),Err(OpError::Capacity));
  let completed=ops.complete(first,IoResult::Cancelled).unwrap();
  assert!(completed.cancel_requested);
  let second=ops.begin(vec![4]).unwrap();
  assert_eq!(first.slot,second.slot);
  assert_ne!(first.generation,second.generation);
  assert_eq!(ops.complete(first,IoResult::Bytes(0)),Err(OpError::Stale));
 }

 #[test]
 fn nested_native_panic_payload_cleanup_does_not_escape_buffer_lease(){
  use std::sync::atomic::{AtomicUsize,Ordering};
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  struct NestedDrop(Arc<AtomicUsize>);
  impl Drop for NestedDrop{
   fn drop(&mut self){
    self.0.fetch_add(1,Ordering::SeqCst);
    panic!("native callback's panic payload destructor");
   }
  }
  let registry=ResidencyRegistry::new();
  let id=[70u8;32];
  registry.register(Arc::new(CodeImage::new(70,id,1,()))).unwrap();
  let ops=OperationTable::new(1);
  let token=ops.begin_pinned(vec![1,2,3],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  let drops=Arc::new(AtomicUsize::new(0));
  let capture=Arc::clone(&drops);
  let returned=ops.with_buffer(token,move|_|{
   std::panic::panic_any(NestedDrop(capture));
  });
  assert_eq!(returned,Err(OpError::CallbackPanicked));
  assert_eq!(drops.load(Ordering::SeqCst),1);
  assert_eq!(registry.pins(id),Ok(1));
  ops.complete(token,IoResult::Failed(-1)).unwrap();
  assert_eq!(registry.pins(id),Ok(0));
  assert!(registry.reclaim(id));
 }
 #[test]
 fn panic_payload_destructor_runs_before_native_buffer_lease_pin_releases(){
  use std::sync::atomic::{AtomicBool,Ordering};
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  struct PanicDrop{
   registry:Arc<ResidencyRegistry>,
   id:[u8;32],
   dropped:Arc<AtomicBool>,
  }
  impl Drop for PanicDrop{
   fn drop(&mut self){
    assert!(self.registry.pins(self.id).unwrap()>0,
     "native panic payload must not outlive buffer lease pin");
    self.dropped.store(true,Ordering::Release);
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[87u8;32];
  registry.register(Arc::new(CodeImage::new(87,id,1,()))).unwrap();
  let ops=OperationTable::new(1);
  let token=ops.begin_pinned(vec![1,2,3],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  let observed=Arc::new(AtomicBool::new(false));
  let watcher=Arc::clone(&registry);
  let complete=Arc::clone(&observed);
  let result=ops.with_buffer(token,move|_bytes|{
   std::panic::panic_any(PanicDrop{registry:watcher,id,dropped:complete});
  });
  assert_eq!(result,Err(OpError::CallbackPanicked));
  assert!(observed.load(Ordering::Acquire));
  // The operation remains alive until its acknowledged completion.
  assert_eq!(registry.pins(id),Ok(1));
  ops.complete(token,IoResult::Failed(-1)).unwrap();
  assert_eq!(registry.pins(id),Ok(0));
  assert!(registry.reclaim(id));
 }

 #[test]
 fn strict_async_requires_arm_and_final_kernel_completion(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let image=[111u8;32];
  registry.register(Arc::new(CodeImage::new(111,image,1,()))).unwrap();
  let table=OperationTable::new(1);
  let token=table.begin_async_pinned(vec![1,2,3,4],
   registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
  assert_eq!(table.complete(token,IoResult::Cancelled),Err(OpError::WrongPhase));
  assert!(matches!(unsafe {table.complete_async(token,IoResult::Bytes(4))},
   Err(OpError::WrongPhase)));
  assert_eq!(table.active(),1);
  assert_eq!(registry.pins(image),Ok(1));
  table.arm_async(token).unwrap();
  assert_eq!(table.arm_async(token),Err(OpError::WrongPhase));
  assert_eq!(table.abort_unsubmitted(token,IoResult::Cancelled),
   Err(OpError::WrongPhase));
  assert!(table.cancel(token).unwrap());
  assert_eq!(table.complete(token,IoResult::Cancelled),Err(OpError::WrongPhase));
  assert_eq!(registry.pins(image),Ok(1));
  assert!(!registry.reclaim(image));
  let completed=unsafe {table.complete_async(token,IoResult::Bytes(2))}.unwrap();
  assert_eq!(completed.outcome.result,IoResult::Bytes(2));
  assert!(completed.outcome.cancel_requested);
  assert!(matches!(unsafe {table.complete_async(token,IoResult::Cancelled)},
   Err(OpError::NotReady)));
  assert_eq!(registry.pins(image),Ok(1));
  assert_eq!(registry.report()[0].pinned_by_reason[RetainReason::Callback as usize],1);
  drop(completed);
  assert_eq!(registry.pins(image),Ok(0));
  assert!(registry.reclaim(image));
 }
 #[test]
 fn strict_async_rejection_and_prepared_cancellation_preserve_tokens(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let image=[112u8;32];
  registry.register(Arc::new(CodeImage::new(112,image,1,()))).unwrap();
  let table=OperationTable::new(1);
  let early=table.begin_async_pinned(vec![9],
   registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
  assert!(table.cancel(early).unwrap());
  assert_eq!(table.arm_async(early),Err(OpError::Cancelled));
  assert!(matches!(unsafe {table.complete_async(early,IoResult::Cancelled)},
   Err(OpError::WrongPhase)));
  assert!(table.abort_unsubmitted(early,IoResult::Cancelled).unwrap().cancel_requested);
  let next=table.begin_async_pinned(vec![10],
   registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
  assert_eq!(next.slot,early.slot);
  assert_ne!(next.generation,early.generation);
  assert_eq!(table.abort_unsubmitted(early,IoResult::Failed(-1)),Err(OpError::Stale));
  table.arm_async(next).unwrap();
  assert_eq!(unsafe {table.submission_rejected(next,IoResult::Bytes(1))},Err(OpError::WrongPhase));
  unsafe {table.submission_rejected(next,IoResult::Failed(-2))}.unwrap();
  assert_eq!(table.active(),0);
  assert_eq!(registry.pins(image),Ok(0));
  assert!(registry.reclaim(image));
 }
 #[test]
 fn strict_async_completion_waits_for_buffer_inspection_to_finish(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let image=[113u8;32];
  registry.register(Arc::new(CodeImage::new(113,image,1,()))).unwrap();
  let table=OperationTable::new(1);
  let token=table.begin_async_pinned(vec![1,2],
   registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
  table.arm_async(token).unwrap();
  table.with_buffer(token,|bytes|{
   assert_eq!(bytes.len(),2);
   assert!(matches!(unsafe {table.complete_async(token,IoResult::Bytes(2))},
    Err(OpError::Busy)));
   assert_eq!(registry.pins(image),Ok(2));
  }).unwrap();
  unsafe {table.complete_async(token,IoResult::Bytes(2))}.unwrap();
  assert_eq!(registry.pins(image),Ok(0));
  assert!(registry.reclaim(image));
 }

 #[test]
 fn kernel_completion_mapper_result_remains_code_pinned_until_destroyed(){
  use std::sync::atomic::{AtomicBool,Ordering};
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  struct NativeResult{
   live:Arc<ResidencyRegistry>,
   id:[u8;32],
   dropped:Arc<AtomicBool>,
  }
  impl Drop for NativeResult{
   fn drop(&mut self){
    assert_eq!(self.live.pins(self.id),Ok(1));
    self.dropped.store(true,Ordering::Release);
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[114u8;32];
  registry.register(Arc::new(CodeImage::new(114,id,1,()))).unwrap();
  let table=OperationTable::new(1);
  let token=table.begin_async_pinned(vec![1],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  table.arm_async(token).unwrap();
  let completion=unsafe {table.complete_async(token,IoResult::Bytes(1))}.unwrap();
  assert_eq!(completion.image_version(),114);
  assert_eq!(table.active(),0);
  assert_eq!(registry.report()[0].pinned_by_reason[RetainReason::NativeIo as usize],0);
  assert_eq!(registry.report()[0].pinned_by_reason[RetainReason::Callback as usize],1);
  let dropped=Arc::new(AtomicBool::new(false));
  let monitor=Arc::clone(&registry);
  let flag=Arc::clone(&dropped);
  let result=completion.dispatch(move|outcome|{
   assert_eq!(outcome.result,IoResult::Bytes(1));
   NativeResult{live:monitor,id,dropped:flag}
  }).unwrap();
  assert!(!registry.reclaim(id));
  assert_eq!(result.version(),114);
  drop(result);
  assert!(dropped.load(Ordering::Acquire));
  assert!(registry.reclaim(id));
 }
 #[test]
 fn kernel_completion_panic_payload_is_destroyed_while_callback_pin_is_live(){
  use std::sync::atomic::{AtomicBool,Ordering};
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  struct NativePanic{
   live:Arc<ResidencyRegistry>,
   id:[u8;32],
   dropped:Arc<AtomicBool>,
  }
  impl Drop for NativePanic{
   fn drop(&mut self){
    assert_eq!(self.live.pins(self.id),Ok(1));
    self.dropped.store(true,Ordering::Release);
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[115u8;32];
  registry.register(Arc::new(CodeImage::new(115,id,1,()))).unwrap();
  let table=OperationTable::new(1);
  let token=table.begin_async_pinned(vec![7],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  table.arm_async(token).unwrap();
  let completion=unsafe {table.complete_async(token,IoResult::Failed(-1))}.unwrap();
  let dropped=Arc::new(AtomicBool::new(false));
  let live=Arc::clone(&registry);
  let done=Arc::clone(&dropped);
  let response=completion.dispatch(move|_|{
   std::panic::panic_any(NativePanic{live,id,dropped:done});
  });
  assert!(matches!(response,Err(OpError::CallbackPanicked)));
  assert!(dropped.load(Ordering::Acquire));
  assert_eq!(registry.pins(id),Ok(0));
  assert!(registry.reclaim(id));
 }

 #[test]
 fn busy_kernel_completion_is_staged_once_and_wakes_last_lease(){
  use std::sync::{Arc,Barrier};
  use std::thread;
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[141u8;32];
  registry.register(Arc::new(CodeImage::new(141,id,1,()))).unwrap();
  let ops=Arc::new(OperationTable::new(1));
  let token=ops.begin_async_pinned(vec![1,2,3],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  ops.arm_async(token).unwrap();
  let entered=Arc::new(Barrier::new(2));
  let released=Arc::new(Barrier::new(2));
  let owner=Arc::clone(&ops);
  let enter=Arc::clone(&entered);
  let release=Arc::clone(&released);
  let inspector=thread::spawn(move||owner.with_buffer(token,|bytes|{
   assert_eq!(bytes.len(),3);
   enter.wait();
   release.wait();
  }));
  entered.wait();
  unsafe {ops.acknowledge_async(token,IoResult::Bytes(3))}.unwrap();
  assert_eq!(unsafe {ops.acknowledge_async(token,IoResult::Bytes(3))},
   Err(OpError::CompletionPending));
  assert_eq!(ops.cancel(token),Err(OpError::CompletionPending));
  assert_eq!(ops.with_buffer(token,|_|()),Err(OpError::CompletionPending));
  assert!(ops.try_take_ready_async().is_none());
  assert_eq!(registry.pins(id),Ok(2));
  let snapshot=ops.shutdown();
  assert_eq!(snapshot.armed,vec![token]);
  assert!(ops.is_stopped());
  assert_eq!(registry.pins(id),Ok(2));
  released.wait();
  inspector.join().unwrap().unwrap();
  let (claimed,completion)=ops.wait_ready_async(Duration::from_secs(2)).unwrap();
  assert_eq!(claimed,token);
  assert_eq!(completion.outcome.result,IoResult::Bytes(3));
  assert!(!completion.outcome.cancel_requested);
  assert_eq!(ops.active(),0);
  assert_eq!(registry.pins(id),Ok(1));
  drop(completion);
  assert!(registry.reclaim(id));
 }
 #[test]
 fn ready_queue_is_bounded_and_reuse_rejects_stale_completion(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[142u8;32];
  registry.register(Arc::new(CodeImage::new(142,id,1,()))).unwrap();
  let ops=OperationTable::new(2);
  let mut tokens=Vec::new();
  for _ in 0..2{
   let token=ops.begin_async_pinned(vec![0],
    registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
   ops.arm_async(token).unwrap();
   unsafe{ops.acknowledge_async(token,IoResult::Cancelled)}.unwrap();
   tokens.push(token);
  }
  assert_eq!(ops.begin(vec![]),Err(OpError::Capacity));
  let first=ops.try_take_ready_async().unwrap();
  assert_eq!(first.0,tokens[0]);
  assert_eq!(ops.active(),1);
  assert_eq!(ops.cancel(tokens[0]),Err(OpError::NotReady));
  drop(first);
  let second=ops.try_take_ready_async().unwrap();
  assert_eq!(second.0,tokens[1]);
  drop(second);
  assert_eq!(ops.active(),0);
  let replacement=ops.begin_async_pinned(vec![8],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  assert!(tokens.iter().any(|old|old.slot==replacement.slot));
  let original=tokens.iter().find(|old|old.slot==replacement.slot).unwrap();
  assert_ne!(original.generation,replacement.generation);
  assert_eq!(unsafe{ops.acknowledge_async(*original,IoResult::Cancelled)},
   Err(OpError::Stale));
  ops.abort_unsubmitted(replacement,IoResult::Cancelled).unwrap();
  assert!(registry.reclaim(id));
 }
 #[test]
 fn shutdown_seals_admission_without_falsely_completing_kernel_work(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[143u8;32];
  registry.register(Arc::new(CodeImage::new(143,id,1,()))).unwrap();
  let ops=OperationTable::new(3);
  let prepared=ops.begin_async_pinned(vec![1],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  let armed=ops.begin_async_pinned(vec![2],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  ops.arm_async(armed).unwrap();
  let sync=ops.begin(vec![3]).unwrap();
  let first=ops.shutdown();
  assert_eq!(first.prepared,vec![prepared]);
  assert_eq!(first.armed,vec![armed]);
  assert_eq!(first.synchronous,vec![sync]);
  assert_eq!(ops.shutdown(),first);
  assert_eq!(ops.begin(vec![]),Err(OpError::Closed));
  assert_eq!(ops.arm_async(prepared),Err(OpError::Closed));
  assert_eq!(registry.pins(id),Ok(2));
  assert!(!registry.reclaim(id));
  ops.abort_unsubmitted(prepared,IoResult::Cancelled).unwrap();
  assert_eq!(registry.pins(id),Ok(1));
  assert_eq!(ops.active(),2);
  // An initial cancellation during shutdown is not proof of completion.
  unsafe{ops.acknowledge_async(armed,IoResult::Cancelled)}.unwrap();
  let (_,event)=ops.try_take_ready_async().unwrap();
  assert!(event.outcome.cancel_requested);
  drop(event);
  ops.complete(sync,IoResult::Cancelled).unwrap();
  assert_eq!(ops.active(),0);
  assert!(registry.reclaim(id));
 }

 #[test]
 fn shutdown_reaps_prepared_but_retains_armed_and_inspected_work(){
  use std::sync::{Arc,Barrier};
  use std::thread;
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[144u8;32];
  registry.register(Arc::new(CodeImage::new(144,id,1,()))).unwrap();
  let ops=Arc::new(OperationTable::new(3));
  let prepared=ops.begin_async_pinned(vec![5],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  let prepared_busy=ops.begin_async_pinned(vec![6],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  let armed=ops.begin_async_pinned(vec![7],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  ops.arm_async(armed).unwrap();
  assert_eq!(ops.stats().prepared,2);
  assert_eq!(ops.stats().armed_waiting_kernel,1);
  let entered=Arc::new(Barrier::new(2));
  let released=Arc::new(Barrier::new(2));
  let task=Arc::clone(&ops);
  let entered2=Arc::clone(&entered);
  let released2=Arc::clone(&released);
  let worker=thread::spawn(move||task.with_buffer(prepared_busy,|_|{
   entered2.wait();
   released2.wait();
  }));
  entered.wait();
  let shutdown=ops.shutdown();
  assert_eq!(shutdown.prepared,vec![prepared,prepared_busy]);
  let removed=ops.abort_prepared_after_shutdown().unwrap();
  assert_eq!(removed.len(),1);
  assert_eq!(removed[0].0,prepared);
  assert_eq!(ops.stats().prepared,1);
  assert_eq!(ops.stats().armed_waiting_kernel,1);
  assert_eq!(ops.with_buffer(prepared_busy,|_|()),Err(OpError::Closed));
  assert_eq!(registry.pins(id),Ok(3));
  released.wait();
  worker.join().unwrap().unwrap();
  let removed=ops.abort_prepared_after_shutdown().unwrap();
  assert_eq!(removed.len(),1);
  assert_eq!(removed[0].0,prepared_busy);
  assert_eq!(ops.stats().prepared,0);
  assert_eq!(registry.pins(id),Ok(1));
  unsafe{ops.acknowledge_async(armed,IoResult::Cancelled)}.unwrap();
  assert_eq!(ops.stats().ready,1);
  assert_eq!(ops.stats().armed_waiting_kernel,0);
  let (_,done)=ops.try_take_ready_async().unwrap();
  drop(done);
  assert_eq!(ops.stats().total,0);
  assert!(registry.reclaim(id));
 }
 #[test]
 fn abandonment_of_unconfirmed_kernel_slot_fails_closed_not_uaf(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[145u8;32];
  registry.register(Arc::new(CodeImage::new(145,id,1,()))).unwrap();
  let ops=OperationTable::new(1);
  let token=ops.begin_async_pinned(vec![77],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  ops.arm_async(token).unwrap();
  assert_eq!(registry.pins(id),Ok(1));
  // A Host bug abandoned its still-kernel-owned operation.
  // Fail-safe deliberately leaks the pinned allocation and CodeImage.
  drop(ops);
  assert_eq!(registry.pins(id),Ok(1));
  assert!(!registry.reclaim(id));
 }

 #[test]
 fn blocked_completion_waiter_wakes_when_last_inspection_returns(){
  use std::sync::mpsc;
  use std::thread;
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[146u8;32];
  registry.register(Arc::new(CodeImage::new(146,id,1,()))).unwrap();
  let ops=Arc::new(OperationTable::new(1));
  let token=ops.begin_async_pinned(vec![9],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  ops.arm_async(token).unwrap();
  let (entered_tx,entered_rx)=mpsc::sync_channel(1);
  let (release_tx,release_rx)=mpsc::sync_channel(1);
  let task=Arc::clone(&ops);
  let inspector=thread::spawn(move||task.with_buffer(token,|_|{
   entered_tx.send(()).unwrap();
   release_rx.recv().unwrap();
  }));
  entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
  unsafe{ops.acknowledge_async(token,IoResult::Bytes(1))}.unwrap();
  let waiter_ops=Arc::clone(&ops);
  let waiter=thread::spawn(move||
   waiter_ops.wait_ready_async(Duration::from_secs(2))
  );
  release_tx.send(()).unwrap();
  inspector.join().unwrap().unwrap();
  let (received,completion)=waiter.join().unwrap().expect("completion was lost");
  assert_eq!(received,token);
  assert_eq!(completion.outcome.result,IoResult::Bytes(1));
  drop(completion);
  assert_eq!(ops.stats().total,0);
  assert!(registry.reclaim(id));
 }
 #[test]
 fn burst_kernel_acks_are_bounded_and_preserve_fifo_delivery(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[147u8;32];
  registry.register(Arc::new(CodeImage::new(147,id,1,()))).unwrap();
  let ops=OperationTable::new(3);
  let mut pending=Vec::new();
  for n in 0..3{
   let token=ops.begin_async_pinned(vec![n],
    registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
   ops.arm_async(token).unwrap();
   pending.push(token);
  }
  let order=[2usize,0,1];
  for &i in &order{
   unsafe{ops.acknowledge_async(pending[i],IoResult::Bytes(1))}.unwrap();
  }
  let stat=ops.stats();
  assert_eq!(stat.ready,3);
  assert_eq!(stat.armed_waiting_kernel,0);
  assert_eq!(stat.deferred_by_inspections,0);
  for i in order{
   let (token,completion)=ops.try_take_ready_async().unwrap();
   assert_eq!(token,pending[i]);
   assert_eq!(completion.outcome.result,IoResult::Bytes(1));
   drop(completion);
  }
  assert!(ops.try_take_ready_async().is_none());
  assert_eq!(ops.stats().total,0);
  assert_eq!(registry.pins(id),Ok(0));
  assert!(registry.reclaim(id));
 }

 #[test]
 fn returned_native_resource_from_buffer_lease_remains_pinned(){
  use std::sync::atomic::{AtomicBool,Ordering};
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  struct NativeReturn{
   registry:Arc<ResidencyRegistry>,
   id:[u8;32],
   dropped:Arc<AtomicBool>,
  }
  impl Drop for NativeReturn{
   fn drop(&mut self){
    assert_eq!(self.registry.pins(self.id),Ok(1));
    self.dropped.store(true,Ordering::Release);
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[148u8;32];
  registry.register(Arc::new(CodeImage::new(148,id,1,()))).unwrap();
  let table=OperationTable::new(2);
  let plain=table.begin(vec![7]).unwrap();
  assert!(matches!(table.with_buffer_pinned(plain,|_|()),Err(OpError::InvalidPinReason)));
  table.complete(plain,IoResult::Cancelled).unwrap();
  let token=table.begin_pinned(vec![4],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  let done=Arc::new(AtomicBool::new(false));
  let owner=Arc::clone(&registry);
  let flag=Arc::clone(&done);
  let returned=table.with_buffer_pinned(token,move|bytes|{
   assert_eq!(bytes, &[4u8]);
   NativeReturn{registry:owner,id,dropped:flag}
  }).unwrap();
  assert_eq!(registry.pins(id),Ok(2));
  table.complete(token,IoResult::Bytes(1)).unwrap();
  assert_eq!(registry.pins(id),Ok(1));
  assert!(!registry.reclaim(id));
  drop(returned);
  assert!(done.load(Ordering::Acquire));
  assert!(registry.reclaim(id));
 }

 #[test]
 fn multiple_completion_waiters_claim_distinct_events(){
  use std::sync::{Arc,Barrier};
  use std::thread;
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[149u8;32];
  registry.register(Arc::new(CodeImage::new(149,id,1,()))).unwrap();
  let ops=Arc::new(OperationTable::new(2));
  let first=ops.begin_async_pinned(vec![1],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  let second=ops.begin_async_pinned(vec![2],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  ops.arm_async(first).unwrap();
  ops.arm_async(second).unwrap();
  let start=Arc::new(Barrier::new(3));
  let mut workers=Vec::new();
  for _ in 0..2{
   let table=Arc::clone(&ops);
   let wait=Arc::clone(&start);
   workers.push(thread::spawn(move||{
    wait.wait();
    table.wait_ready_async(Duration::from_secs(3))
     .map(|(token,completion)|{
      let result=completion.outcome.result;
      drop(completion);
      (token,result)
     })
   }));
  }
  start.wait();
  unsafe{ops.acknowledge_async(second,IoResult::Bytes(1))}.unwrap();
  unsafe{ops.acknowledge_async(first,IoResult::Bytes(1))}.unwrap();
  let mut delivered=Vec::new();
  for worker in workers{
   delivered.push(worker.join().unwrap().expect("lost completion"));
  }
  delivered.sort_by_key(|(token,_)|token.slot);
  let mut expected=vec![(first,IoResult::Bytes(1)),(second,IoResult::Bytes(1))];
  expected.sort_by_key(|(token,_)|token.slot);
  assert_eq!(delivered,expected);
  assert_eq!(ops.stats().total,0);
  assert!(registry.reclaim(id));
 }
 
 #[test]
 fn kernel_buffer_keeps_exact_allocation_stable_through_os_submission(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[151u8;32];
  registry.register(Arc::new(CodeImage::new(151,id,1,()))).unwrap();
  let ops=OperationTable::new(1);
  let token=ops.begin_async_pinned(vec![3,4,5],
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  assert!(matches!(ops.retain_kernel_buffer(token),Err(OpError::WrongPhase)));
  ops.arm_async(token).unwrap();
  let buffer=ops.retain_kernel_buffer(token).unwrap();
  assert_eq!(buffer.len(),3);
  assert_eq!(unsafe {std::slice::from_raw_parts(buffer.as_ptr(),buffer.len())},
   &[3,4,5]);
  unsafe {ops.acknowledge_async(token,IoResult::Bytes(3))}.unwrap();
  assert!(matches!(ops.retain_kernel_buffer(token),
   Err(OpError::CompletionPending)));
  let (_,result)=ops.try_take_ready_async().unwrap();
  assert_eq!(result.outcome.result,IoResult::Bytes(3));
  drop(result);
  drop(buffer);
  assert!(registry.reclaim(id));
 }
 
 #[test]
 fn kernel_receive_tracks_bounds_without_aliasing_native_write_buffer(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let registry=ResidencyRegistry::new();
  let id=[152u8;32];
  registry.register(Arc::new(CodeImage::new(152,id,1,()))).unwrap();
  let table=OperationTable::new(1);
  let token=table.begin_async_receive_pinned(16,
   registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  assert_eq!(table.with_buffer(token,|_|()),Err(OpError::WrongPhase));
  table.arm_async(token).unwrap();
  assert!(matches!(table.retain_kernel_buffer(token),Err(OpError::WrongPhase)));
  assert_eq!(unsafe{table.acknowledge_async(token,IoResult::Bytes(17))},
   Err(OpError::InvalidToken));
  assert_eq!(table.active(),1);
  unsafe{table.acknowledge_async(token,IoResult::Bytes(16))}.unwrap();
  assert_eq!(table.stats().ready,1);
  let (_,completion)=table.try_take_ready_async().unwrap();
  assert_eq!(completion.outcome.result,IoResult::Bytes(16));
  assert_eq!(registry.pins(id),Ok(1));
  drop(completion);
  assert!(registry.reclaim(id));
 }

 #[test]
 fn signal_wait_does_not_steal_ready_token_from_full_duplex_driver(){
  use cel_code_lifetime::CodeImage;
  use cel_lifecycle::ResidencyRegistry;
  let images=ResidencyRegistry::new();
  let id=[153u8;32];
  images.register(Arc::new(CodeImage::new(153,id,1,()))).unwrap();
  let table=OperationTable::new(1);
  let token=table.begin_async_receive_pinned(8,
   images.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
  table.arm_async(token).unwrap();
  unsafe{table.acknowledge_async(token,IoResult::Bytes(4))}.unwrap();
  assert!(table.wait_for_ready_signal(Duration::from_millis(1)));
  assert_eq!(table.stats().ready,1);
  let (actual,completion)=table.try_take_ready_async().unwrap();
  assert_eq!(actual,token);
  assert_eq!(completion.outcome.result,IoResult::Bytes(4));
  drop(completion);
  assert!(images.reclaim(id));
 }
}
