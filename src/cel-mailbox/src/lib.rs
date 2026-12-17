//! Bounded indexed Actor mailbox with selective receive.
//!
//! One global intrusive doubly-linked queue (sequence-keyed HashMap)
//! plus per-tag FIFO indexes. Sending, recv_any and recv_tag remove
//! messages in expected O(1) instead of BTreeMap O(log N).
//! No messages are copied; only sequence IDs appear in tag indexes.
//! All queue state is changed under ONE mutex, so tag/global FIFO,
//! capacity and lost-wakeup invariants remain consistent.
use std::cmp::Reverse;
use std::collections::{BinaryHeap,HashMap,HashSet};
use std::collections::hash_map::Entry;
use std::hash::{BuildHasher,Hash,Hasher};

#[derive(Clone,Copy,Default)]
struct FastBuildHasher;
struct FastHasher(u64);
impl Hasher for FastHasher{
 #[inline(always)]
 fn finish(&self)->u64{self.0}
 #[inline(always)]
 fn write(&mut self,bytes:&[u8]){
  let mut h=self.0;
  let (chunks, remainder) = bytes.as_chunks::<8>();
  for chunk in chunks {
   let v = u64::from_ne_bytes(*chunk);
   h = (h.rotate_left(5) ^ v).wrapping_mul(0x517cc1b727220a95);
  }
  for &b in remainder {
   h=(h.rotate_left(5)^u64::from(b)).wrapping_mul(0x517cc1b727220a95);
  }
  self.0=h;
 }
 #[inline(always)]
 fn write_u64(&mut self,i:u64){
  self.0=(self.0.rotate_left(5)^i).wrapping_mul(0x517cc1b727220a95);
 }
 #[inline(always)]
 fn write_u128(&mut self,i:u128){
  self.write_u64(i as u64);
  self.write_u64((i>>64) as u64);
 }
 #[inline(always)]
 fn write_usize(&mut self,i:usize){
  self.write_u64(i as u64);
 }
}
impl BuildHasher for FastBuildHasher{
 type Hasher=FastHasher;
 #[inline(always)]
 fn build_hasher(&self)->FastHasher{FastHasher(0)}
}
use std::sync::Arc;
pub mod reference;
pub use reference::{Reference,RefError};
pub type RefMailbox<M> = TaggedMailbox<M,Reference>;
#[cfg(test)]
#[path="ref_tests.rs"]
mod ref_tests;
use std::sync::{Condvar,Mutex,MutexGuard};
use std::time::{Duration,Instant};

pub type Tag=u64;
/// Fairness cap for one selective or global receive turn. Larger
/// caller limits are serviced incrementally across repeated calls,
/// so one slow consumer cannot hold the mailbox mutex indefinitely.
pub const MAX_RECEIVE_BATCH:usize=4096;
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum RecvError{Timeout,Closed}
#[derive(Debug,PartialEq,Eq)]
pub enum SendError<M>{Full(M),Closed(M),SequenceExhausted(M)}
/// A tagged batch is admitted as ONE transaction. Failure returns the
/// original ordered (tag, payload) vector with no copied messages.
#[derive(Debug,PartialEq,Eq)]
pub enum SendBatchError<M,K=Tag>{
 Full(Vec<(K,M)>),
 Closed(Vec<(K,M)>),
 SequenceExhausted(Vec<(K,M)>),
}
/// Atomic pending-message migration between same-type mailboxes.
/// No messages or native pins are taken on any failure.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum HandoffError {
 SameMailbox,
 DestinationClosed,
 DestinationFull,
 SequenceExhausted,
 Allocation,
 Busy,
}
impl<M,K> SendBatchError<M,K>{
 pub fn into_messages(self)->Vec<(K,M)>{
  match self{
   Self::Full(items)|Self::Closed(items)|
   Self::SequenceExhausted(items)=>items,
  }
 }
}
struct Node<M,K>{
 sequence:u64,
 tag:K,value:Option<M>,
 /// Intrusive global FIFO links (slab indices).
 previous:Option<usize>,next:Option<usize>,
 /// Intrusive per-tag FIFO links (slab indices). Avoid allocating a separate
 /// VecDeque of sequence IDs for every distinct tag and eliminate per-node hashing.
 tag_previous:Option<usize>,tag_next:Option<usize>,
}
#[derive(Default)]
struct TagList{
 first:Option<usize>,last:Option<usize>,len:usize,
}
struct NodeSlab<M,K>{
 slots:Vec<Option<Node<M,K>>>,
 free:Vec<usize>,
 live:usize,
}
impl<M,K> Default for NodeSlab<M,K>{
 fn default()->Self{Self{slots:Vec::new(),free:Vec::new(),live:0}}
}
impl<M,K> NodeSlab<M,K>{
 #[inline]
 fn len(&self)->usize{self.live}
 #[inline]
 fn is_empty(&self)->bool{self.live==0}
 #[inline]
 fn insert(&mut self,node:Node<M,K>)->usize{
  self.live+=1;
  if let Some(idx)=self.free.pop(){
   self.slots[idx]=Some(node);
   idx
  }else{
   let idx=self.slots.len();
   self.slots.push(Some(node));
   idx
  }
 }
 #[inline]
 fn get(&self,idx:usize)->Option<&Node<M,K>>{
  self.slots.get(idx)?.as_ref()
 }
 #[inline]
 fn get_mut(&mut self,idx:usize)->Option<&mut Node<M,K>>{
  self.slots.get_mut(idx)?.as_mut()
 }
 #[inline]
 fn remove(&mut self,idx:usize)->Option<Node<M,K>>{
  let node=self.slots.get_mut(idx)?.take()?;
  self.live-=1;
  if self.live==0{
   self.slots.clear();
   self.free.clear();
   if self.slots.capacity()>64{self.slots.shrink_to(16);}
   if self.free.capacity()>64{self.free.shrink_to(16);}
  }else{
   self.free.push(idx);
  }
  Some(node)
 }
 fn try_reserve(&mut self,additional:usize)->Result<(),std::collections::TryReserveError>{
  let need=additional.saturating_sub(self.free.len());
  if need>0{self.slots.try_reserve(need)?;}
  Ok(())
 }
}
struct Queue<M,K>{
 nodes:NodeSlab<M,K>,
 by_tag:HashMap<K,TagList,FastBuildHasher>,
 first:Option<usize>,last:Option<usize>,
 next_sequence:u64,closed:bool,capacity:usize,claimed:usize,waiters:usize,
}
pub struct TaggedMailbox<M,K=Tag> where K:Copy+Eq+Hash+Ord{
 state:Mutex<Queue<M,K>>,wake:Condvar,
}
/// A reserved message keeps its ORIGINAL queue links and capacity slot until
/// commit. Dropping the receipt restores the value at precisely that position.
/// No user payload is cloned or destroyed while holding the queue mutex.
pub struct ReceiveClaim<M,K=Tag> where K:Copy+Eq+Hash+Ord{
 mailbox:Arc<TaggedMailbox<M,K>>,slot:usize,sequence:u64,key:K,value:Option<M>,
}
impl<M,K:Copy+Eq+Hash+Ord> ReceiveClaim<M,K>{
 pub fn key(&self)->K{self.key}
 pub fn value(&self)->&M{self.value.as_ref().expect("live receive claim")}
 pub fn sequence(&self)->u64{self.sequence}
 pub fn commit(mut self)->M{
  let retired = {
   let mut state = lock(&self.mailbox.state);
   let retired = if state.nodes.get(self.slot).is_some_and(|n|n.sequence==self.sequence){
    state.detach(self.slot)
   }else{None};
   self.mailbox.notify_receivers(&state);
   retired
  };
  drop(retired);
  self.value.take().expect("live receive claim")
 }
}
impl<M,K:Copy+Eq+Hash+Ord> Drop for ReceiveClaim<M,K>{
 fn drop(&mut self){
  let Some(value)=self.value.take() else{return;};
  let mut value=Some(value);
  {
   let mut state=lock(&self.mailbox.state);
   if let Some(node)=state.nodes.get_mut(self.slot).filter(|n|n.sequence==self.sequence){
    debug_assert!(node.value.is_none());node.value=value.take();state.claimed-=1;
   }
   self.mailbox.notify_receivers(&state);
  }
  drop(value);
 }
}
fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
 m.lock().unwrap_or_else(|p|p.into_inner())
}
impl<M,K:Copy+Eq+Hash+Ord> Queue<M,K>{
 fn append(&mut self,tag:K,value:M)->Result<(),SendError<M>>{
  if self.closed{return Err(SendError::Closed(value));}
  if self.nodes.len()>=self.capacity{return Err(SendError::Full(value));}
  if self.next_sequence==u64::MAX{
   return Err(SendError::SequenceExhausted(value));
  }
  self.append_unchecked(tag,value);
  Ok(())
 }
 /// Caller already owns the queue lock and has reserved BOTH slot
 /// capacity and the entire sequence number range.
 fn append_unchecked(&mut self,tag:K,value:M){
  let sequence=self.next_sequence;
  self.next_sequence+=1;
  let previous=self.last;
  let list=self.by_tag.entry(tag).or_default();
  let tag_previous=list.last;
  let slot=self.nodes.insert(Node{
   sequence,tag,value:Some(value),previous,next:None,
   tag_previous,tag_next:None,
  });
  if list.first.is_none(){list.first=Some(slot);}
  list.last=Some(slot);
  list.len+=1;
  if let Some(last)=previous{
   self.nodes.get_mut(last).expect("global last node").next=Some(slot);
  }else{
   self.first=Some(slot);
  }
  if let Some(last)=tag_previous{
   self.nodes.get_mut(last).expect("tag last node").tag_next=Some(slot);
  }
  self.last=Some(slot);
 }
 fn detach(&mut self,slot:usize)->Option<Node<M,K>>{
  let node=self.nodes.remove(slot)?;
  if node.value.is_none(){self.claimed-=1;}
  if let Some(previous)=node.previous{
   self.nodes.get_mut(previous).expect("previous global node")
    .next=node.next;
  }else{
   self.first=node.next;
  }
  if let Some(next)=node.next{
   self.nodes.get_mut(next).expect("next global node")
    .previous=node.previous;
  }else{
   self.last=node.previous;
  }
  // Unlink the same message from its tag list in O(1), without an
  // independently allocated VecDeque and without retaining dead IDs.
  if let Some(previous)=node.tag_previous{
   self.nodes.get_mut(previous).expect("previous tag node")
    .tag_next=node.tag_next;
  }
  if let Some(next)=node.tag_next{
   self.nodes.get_mut(next).expect("next tag node")
    .tag_previous=node.tag_previous;
  }
  if let Entry::Occupied(mut occ)=self.by_tag.entry(node.tag){
   let list=occ.get_mut();
   if list.len<=1{
    occ.remove();
    if self.by_tag.is_empty()&&self.by_tag.capacity()>64{
     self.by_tag.shrink_to(16);
    }
   }else{
    if list.first==Some(slot){list.first=node.tag_next;}
    if list.last==Some(slot){list.last=node.tag_previous;}
    list.len-=1;
   }
  }
  Some(node)
 }
 fn pop_tag(&mut self,tag:K)->Option<M>{
  let slot=self.by_tag.get(&tag)?.first?;
  self.nodes.get(slot)?.value.as_ref()?;
  let node=self.detach(slot).expect("tag head links to live node");
  debug_assert!(node.tag==tag);
  node.value
 }
 fn pop_first(&mut self)->Option<(K,M)>{
  let slot=self.first?;
  self.nodes.get(slot)?.value.as_ref()?;
  let node=self.detach(slot).expect("global first links to live node");
  Some((node.tag,node.value.expect("unclaimed node")))
 }
 /// Return the OLDEST global message matching any of the supplied tags.
 /// Only per-tag head sequences need inspection (O(tag_count), not
 /// O(mailbox_size)); each list is ordered by its sequence number.
 /// Repeated/absent tags do not change ordering or correctness.
 fn pop_select(&mut self,tags:&[K])->Option<(K,M)>{
  let (_,slot)=tags.iter()
   .filter_map(|tag|self.by_tag.get(tag).and_then(|list|list.first))
   .filter_map(|slot|self.nodes.get(slot).filter(|n|n.value.is_some()).map(|n|(n.sequence,slot)))
   .min_by_key(|&(seq,_)|seq)?;
  let node=self.detach(slot).expect("selected tag head remains indexed");
  Some((node.tag,node.value.expect("unclaimed node")))
 }
 /// Merge each selected per-tag FIFO by global sequence, without
 /// rescanning every tag after every message. A min-heap holds at most
 /// one current head for each DISTINCT selected and present tag.
 /// This is O(unique tags + extracted * log(unique tags)) instead
 /// of O(extracted * tags.len()) in a large selective batch.
 fn pop_select_batch(&mut self,tags:&[K],max:usize)->Vec<(K,M)>{
  let limit=max.min(self.nodes.len()).min(MAX_RECEIVE_BATCH);
  let mut result=Vec::with_capacity(limit);
  if limit==0||tags.is_empty(){return result;}
  let mut seen=HashSet::new();
  let mut candidates=BinaryHeap::new();
  for &tag in tags{
   if seen.insert(tag){
    if let Some(slot)=self.by_tag.get(&tag).and_then(|list|list.first){
     if let Some(node)=self.nodes.get(slot).filter(|n|n.value.is_some()){
      candidates.push(Reverse((node.sequence,slot,tag)));
     }
    }
   }
  }
  for _ in 0..limit{
   let Some(Reverse((_,slot,tag)))=candidates.pop() else{break;};
   debug_assert_eq!(
    self.by_tag.get(&tag).and_then(|list|list.first),
    Some(slot),
    "selective heap head must be current"
   );
   let node=self.detach(slot).expect("heap head links to live node");
   result.push((tag,node.value.expect("unclaimed node")));
   if let Some(next)=self.by_tag.get(&tag).and_then(|list|list.first){
    if let Some(node)=self.nodes.get(next).filter(|n|n.value.is_some()){
     candidates.push(Reverse((node.sequence,next,tag)));
    }
   }
  }
  result
 }
}
impl<M,K:Copy+Eq+Hash+Ord> TaggedMailbox<M,K>{
 pub fn new(capacity:usize)->Self{
  Self{
   state:Mutex::new(Queue{
    nodes:NodeSlab::default(),by_tag:HashMap::with_hasher(FastBuildHasher),
    first:None,last:None,next_sequence:1,
    closed:false,capacity,claimed:0,waiters:0,
   }),wake:Condvar::new(),
  }
 }
 pub fn len(&self)->usize{lock(&self.state).nodes.len()}
 /// Includes a value currently held by a claim until that claim commits.
 pub fn contains_tag(&self,key:K)->bool{lock(&self.state).by_tag.contains_key(&key)}
 pub fn claimed(&self)->usize{lock(&self.state).claimed}
 /// O(1) exact-key claim. An earlier in-flight receive for the same key
 /// blocks that key's next value until commit/release, preserving key FIFO.
 pub fn try_claim(self:&Arc<Self>,key:K)->Result<Option<ReceiveClaim<M,K>>,RecvError>{
  let mut state=lock(&self.state);
  if let Some(slot)=state.by_tag.get(&key).and_then(|list|list.first){
   if let Some(node)=state.nodes.get_mut(slot){
    if let Some(value)=node.value.take(){
     let sequence=node.sequence;
     state.claimed+=1;
     return Ok(Some(ReceiveClaim{mailbox:Arc::clone(self),slot,sequence,key,value:Some(value)}));
    }
   }
  }
  if state.closed&&state.claimed==0{Err(RecvError::Closed)}else{Ok(None)}
 }
 /// O(number of selected keys), independent of unmatched mailbox length.
 /// Selection always chooses the minimum global insertion sequence.
 pub fn try_claim_select(self:&Arc<Self>,keys:&[K])->Result<Option<ReceiveClaim<M,K>>,RecvError>{
  let mut state=lock(&self.state);
  let candidate=keys.iter().filter_map(|key|state.by_tag.get(key).and_then(|list|list.first))
   .filter_map(|slot|state.nodes.get(slot).filter(|n|n.value.is_some()).map(|n|(n.sequence,slot)))
   .min_by_key(|&(seq,_)|seq);
  if let Some((sequence,slot))=candidate{
   let node=state.nodes.get_mut(slot).expect("indexed claim");
   let key=node.tag;let value=node.value.take();state.claimed+=1;
   return Ok(Some(ReceiveClaim{mailbox:Arc::clone(self),slot,sequence,key,value}));
  }
  if state.closed&&state.claimed==0{Err(RecvError::Closed)}else{Ok(None)}
 }
 pub fn is_empty(&self)->bool{self.len()==0}
 /// A snapshot, NOT a capacity reservation: concurrent sends can
 /// change this headroom immediately. Closed mailboxes report zero.
 pub fn available_capacity(&self)->usize{
  let queue=lock(&self.state);
  if queue.closed{0}else{queue.capacity.saturating_sub(queue.nodes.len())}
 }
 /// Closing rejects new sends but permits draining already enqueued
 /// messages. An empty closed mailbox wakes and returns Closed.
 pub fn close(&self){
  let mut state=lock(&self.state);
  if state.closed{return;}
  state.closed=true;
  drop(state);
  // Waiters must see closure before notification; wakeups are
  // deliberately issued after releasing the contended queue mutex.
  self.wake.notify_all();
 }
 /// Atomically stop admission and take ownership of ALL queued
 /// messages, preserving global FIFO. Unlike close(), no pending
 /// message remains for consumers to receive afterwards.
 ///
 /// Ownership moves to the caller; user message Drop, native image
 /// releases and deserialization MUST happen OUTSIDE this lock.
 /// Concurrent receivers may have already taken earlier messages.
 /// Repeated calls return an empty vector.
 pub fn close_and_take_pending(&self)->Vec<(K,M)>{
  let (mut pending,head)={
   let mut queue=lock(&self.state);
   queue.closed=true;
   let head=queue.first.take();
   queue.last=None;
   queue.by_tag.clear();
   queue.claimed=0;
   (std::mem::take(&mut queue.nodes),head)
  };
  self.wake.notify_all();
  let mut messages=Vec::with_capacity(pending.len());
  let mut next=head;
  while let Some(slot)=next{
   let node=pending.remove(slot).expect("global FIFO chain is intact");
   next=node.next;
   if let Some(value)=node.value{messages.push((node.tag,value));}
  }
  debug_assert!(pending.is_empty());
  messages
 }
 // Hold the mutex through notify_one so a newly sleeping, nonmatching waiter
 // cannot take a wakeup intended for the sole registered receiver.
 fn notify_receivers(&self, state:&MutexGuard<'_,Queue<M,K>>) {
  match state.waiters {
   0 => {},
   1 => self.wake.notify_one(),
   // Predicates can select different tags. Every matching waiter must get a chance.
   _ => self.wake.notify_all(),
  }
 }
 pub fn try_send(&self,tag:K,message:M)->Result<(),SendError<M>>{
  let mut state=lock(&self.state);
  state.append(tag,message)?;
  self.notify_receivers(&state);
  Ok(())
 }
 /// Append all tagged messages under one lock, preserving both global
 /// FIFO and independent per-tag FIFO. A failed batch leaves the
 /// mailbox COMPLETELY unchanged and returns the original Vec.
 /// The entire sequence range is preflighted before the first write.
 /// Empty batches are no-ops, including after close.
 pub fn try_send_batch(
  &self,messages:Vec<(K,M)>
 )->Result<(),SendBatchError<M,K>>{
  if messages.is_empty(){return Ok(());}
  let mut state=lock(&self.state);
  if state.closed{return Err(SendBatchError::Closed(messages));}
  if messages.len()>state.capacity.saturating_sub(state.nodes.len()){
   return Err(SendBatchError::Full(messages));
  }
  let Some(count)=u64::try_from(messages.len()).ok() else{
   return Err(SendBatchError::SequenceExhausted(messages));
  };
  if state.next_sequence.checked_add(count).is_none(){
   return Err(SendBatchError::SequenceExhausted(messages));
  }
  for (tag,message) in messages{
   state.append_unchecked(tag,message);
  }
  self.notify_receivers(&state);
  Ok(())
 }
 /// Transfer ALL pending messages from this mailbox into another
 /// mailbox of the same type. This is intended for a same-process
 /// Actor restart or versioned-message-queue handoff.
 ///
 /// Two mutexes are always acquired in address order, preventing
 /// simultaneous A->B and B->A handoffs from deadlocking.
 /// Preflight capacity, sequence range and allocations before any
 /// source mutation. On success the source is closed, the destination
 /// retains its own older messages and receives the source batch in
 /// original global FIFO order, including per-tag FIFO.
 /// On failure NEITHER mailbox changes and the source remains open
 /// if it was open before the attempt.
 ///
 /// The operation holds both queue locks for the O(message_count)
 /// transfer. No user callback, destructor or native code runs inside.
 pub fn try_handoff_to(&self,destination:&Self)->Result<usize,HandoffError>{
  if std::ptr::eq(self,destination){return Err(HandoffError::SameMailbox);}
  let source_address=std::ptr::addr_of!(self.state) as usize;
  let destination_address=std::ptr::addr_of!(destination.state) as usize;
  let outcome=if source_address<destination_address{
   let mut source=lock(&self.state);
   let mut target=lock(&destination.state);
   Self::handoff_locked(&mut source,&mut target)
  }else{
   let mut target=lock(&destination.state);
   let mut source=lock(&self.state);
   Self::handoff_locked(&mut source,&mut target)
  };
  if outcome.is_ok(){
   self.wake.notify_all();
   destination.wake.notify_all();
  }
  outcome
 }
 fn handoff_locked(source:&mut Queue<M,K>,target:&mut Queue<M,K>)
  ->Result<usize,HandoffError>{
  if target.closed{return Err(HandoffError::DestinationClosed);}
  if source.claimed!=0||target.claimed!=0{return Err(HandoffError::Busy);}
  let count=source.nodes.len();
  if count>target.capacity.saturating_sub(target.nodes.len()){
   return Err(HandoffError::DestinationFull);
  }
  let Some(count64)=u64::try_from(count).ok() else{
   return Err(HandoffError::SequenceExhausted);
  };
  if target.next_sequence.checked_add(count64).is_none(){
   return Err(HandoffError::SequenceExhausted);
  }
  // Make allocation failure a recoverable preflight error. After these
  // reserves, inserting u64 keys for each moved node is allocation-free.
  target.nodes.try_reserve(count).map_err(|_|HandoffError::Allocation)?;
  let new_tags=source.by_tag.keys()
   .filter(|tag|!target.by_tag.contains_key(tag)).count();
  target.by_tag.try_reserve(new_tags)
   .map_err(|_|HandoffError::Allocation)?;
  for _ in 0..count{
   let (tag,message)=source.pop_first()
    .expect("source FIFO count remains stable under two queue locks");
   target.append_unchecked(tag,message);
  }
  source.closed=true;
  debug_assert!(source.nodes.is_empty()&&source.by_tag.is_empty());
  Ok(count)
 }
 /// Nonblocking tagged receive for Actor schedulers. Open and empty
 /// returns Ok(None); closed and empty returns Closed. The original
 /// message is moved without cloning or waiting on an OS condvar.
 pub fn try_recv_tag(&self,tag:K)->Result<Option<M>,RecvError>{
  let mut queue=lock(&self.state);
  if let Some(value)=queue.pop_tag(tag){return Ok(Some(value));}
  if queue.closed&&queue.claimed==0{Err(RecvError::Closed)}else{Ok(None)}
 }
 /// Nonblocking global oldest receive; retains stable FIFO order
 /// even if earlier messages from other tags were selectively removed.
 pub fn try_recv_any(&self)->Result<Option<(K,M)>,RecvError>{
  let mut queue=lock(&self.state);
  if let Some(value)=queue.pop_first(){return Ok(Some(value));}
  if queue.closed&&queue.claimed==0{Err(RecvError::Closed)}else{Ok(None)}
 }
 /// Nonblocking receive matching ANY tag in the supplied set.
 /// Of all eligible messages, returns the one with the earliest
 /// global insertion sequence (the Erlang mailbox-order rule).
 /// Complexity O(tags.len()) regardless of unmatched mailbox depth.
 /// An empty tag slice never matches; on an open mailbox it returns
 /// Ok(None). Closed and drained mailboxes return Closed.
 pub fn try_recv_select(&self,tags:&[K])
  ->Result<Option<(K,M)>,RecvError>{
  let mut queue=lock(&self.state);
  if let Some(message)=queue.pop_select(tags){return Ok(Some(message));}
  if queue.closed&&queue.claimed==0{Err(RecvError::Closed)}else{Ok(None)}
 }
 /// Bounded nonblocking receive of the oldest messages matching
 /// ANY selected tag. Order is GLOBAL FIFO among matching messages;
 /// unselected messages are left in place.
 /// Duplicate tags are accepted but waste lookup work.
 pub fn try_recv_select_batch(&self,tags:&[K],max:usize)
  ->Result<Vec<(K,M)>,RecvError>{
  if max==0{return Ok(Vec::new());}
  let mut queue=lock(&self.state);
  let batch=queue.pop_select_batch(tags,max);
  if batch.is_empty()&&queue.closed&&queue.claimed==0{Err(RecvError::Closed)}
  else{Ok(batch)}
 }
 /// Drain a bounded consecutive batch under ONE mailbox lock,
 /// reducing lock and condvar overhead for throughput-oriented Actor
 /// pumps. A batch does not change ordering or bypass backpressure.
 pub fn try_recv_any_batch(
  &self,max:usize
 )->Result<Vec<(K,M)>,RecvError>{
  if max==0{return Ok(Vec::new());}
  let mut queue=lock(&self.state);
  let count=max.min(queue.nodes.len()).min(MAX_RECEIVE_BATCH);
  let mut batch=Vec::with_capacity(count);
  for _ in 0..count{
   let Some(message)=queue.pop_first() else{break;};
   batch.push(message);
  }
  if batch.is_empty()&&queue.closed&&queue.claimed==0{Err(RecvError::Closed)}
  else{Ok(batch)}
 }
 /// Bounded per-tag batch, preserving that tag's FIFO while leaving
 /// unrelated messages' global order unmodified.
 pub fn try_recv_tag_batch(
  &self,tag:K,max:usize
 )->Result<Vec<M>,RecvError>{
  if max==0{return Ok(Vec::new());}
  let mut queue=lock(&self.state);
  let count=queue.by_tag.get(&tag).map_or(0,|list|list.len);
  let count=max.min(count).min(MAX_RECEIVE_BATCH);
  let mut batch=Vec::with_capacity(count);
  for _ in 0..count{
   let Some(message)=queue.pop_tag(tag) else{break;};
   batch.push(message);
  }
  if batch.is_empty()&&queue.closed&&queue.claimed==0{Err(RecvError::Closed)}
  else{Ok(batch)}
 }
 fn wait_until<R>(
  &self,timeout:Duration,mut take:impl FnMut(&mut Queue<M,K>)->Option<R>
 )->Result<R,RecvError>{
  let deadline=Instant::now().checked_add(timeout)
   .ok_or(RecvError::Timeout)?;
  let mut state=lock(&self.state);
  loop{
   if let Some(value)=take(&mut state){return Ok(value);}
   if state.closed&&state.claimed==0{return Err(RecvError::Closed);}
   let now=Instant::now();
   if now>=deadline{return Err(RecvError::Timeout);}
   state.waiters+=1;
   state=self.wake.wait_timeout(state,deadline.duration_since(now))
    .unwrap_or_else(|p|p.into_inner()).0;
   state.waiters-=1;
  }
 }
 /// Wait for the globally-oldest message matching one of several
 /// tags. The unmatched mailbox can grow without affecting lookup
 /// complexity. Empty selection immediately returns Timeout rather
 /// than blocking on an impossible predicate.
 pub fn recv_select(&self,tags:&[K],timeout:Duration)
  ->Result<(K,M),RecvError>{
  if tags.is_empty(){return Err(RecvError::Timeout);}
  self.wait_until(timeout,|queue|queue.pop_select(tags))
 }
 pub fn recv_tag(&self,tag:K,timeout:Duration)->Result<M,RecvError>{
  self.wait_until(timeout,|queue|queue.pop_tag(tag))
 }
 pub fn recv_any(&self,timeout:Duration)->Result<(K,M),RecvError>{
  self.wait_until(timeout,Queue::pop_first)
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 #[test]
 fn huge_batch_limit_is_bounded_per_turn_without_losing_fifo(){
  let q=TaggedMailbox::new(9000);
  let items=(0..8200u64).map(|n|(n%3,n)).collect::<Vec<_>>();
  q.try_send_batch(items.clone()).unwrap();
  let first=q.try_recv_any_batch(usize::MAX).unwrap();
  assert_eq!(first,items[..MAX_RECEIVE_BATCH].to_vec());
  assert_eq!(q.len(),items.len()-MAX_RECEIVE_BATCH);
  let second=q.try_recv_any_batch(usize::MAX).unwrap();
  assert_eq!(second,items[MAX_RECEIVE_BATCH..(2*MAX_RECEIVE_BATCH)].to_vec());
  let last=q.try_recv_any_batch(usize::MAX).unwrap();
  assert_eq!(last,items[(2*MAX_RECEIVE_BATCH)..].to_vec());
  assert_eq!(q.len(),0);
 }
 #[test]
 fn tag_and_multitag_batches_respect_same_fairness_cap(){
  let q=TaggedMailbox::new(10000);
  let items=(0..9000u64).map(|n|(n%2,n)).collect::<Vec<_>>();
  q.try_send_batch(items).unwrap();
  let tagged=q.try_recv_tag_batch(0,usize::MAX).unwrap();
  assert_eq!(tagged.len(),MAX_RECEIVE_BATCH);
  assert_eq!(tagged[0],0);
  assert_eq!(tagged[MAX_RECEIVE_BATCH-1],8190);
  let selected=q.try_recv_select_batch(&[0,1],usize::MAX).unwrap();
  assert_eq!(selected.len(),MAX_RECEIVE_BATCH);
  assert_eq!(q.len(),9000-2*MAX_RECEIVE_BATCH);
  let tail=q.try_recv_select_batch(&[0,1],usize::MAX).unwrap();
  assert_eq!(tail.len(),9000-2*MAX_RECEIVE_BATCH);
  assert_eq!(q.len(),0);
 }
 #[test]
 fn selective_receive_matches_reference_fifo_under_mixed_tags(){
  let q=TaggedMailbox::new(100);
  let mut expected=Vec::<(Tag,u64)>::new();
  let mut seed=0x8b72c02f8a6d4521u64;
  let mut next_value=0u64;
  for step in 0..2600{
   seed^=seed<<13;seed^=seed>>7;seed^=seed<<17;
   if step%5<=1&&expected.len()<98{
    let tag=(seed>>9)%17;
    q.try_send(tag,next_value).unwrap();
    expected.push((tag,next_value));
    next_value+=1;
   }else{
    let tags=[
     (seed>>7)%17,
     (seed>>15)%17,
     (seed>>21)%17,
    ];
    let selected=expected.iter().position(|(tag,_)|tags.contains(tag))
     .map(|index|expected.remove(index));
    assert_eq!(q.try_recv_select(&tags),Ok(selected),
     "the oldest matching message must win, never tag-list priority");
   }
   assert_eq!(q.len(),expected.len());
  }
  assert_eq!(q.try_recv_any_batch(usize::MAX),Ok(expected));
  assert!(q.is_empty());
 }
 #[test]
 fn handoff_moves_native_owned_payloads_without_copy_or_drop(){
  use std::sync::Arc;
  use std::sync::atomic::{AtomicUsize,Ordering};
  #[derive(Debug)]
  struct Owned(Arc<AtomicUsize>);
  impl Drop for Owned{
   fn drop(&mut self){self.0.fetch_add(1,Ordering::SeqCst);}
  }
  let released=Arc::new(AtomicUsize::new(0));
  let old=TaggedMailbox::new(3);
  let next=TaggedMailbox::new(3);
  for tag in 0..3{
   old.try_send(tag,Owned(Arc::clone(&released))).unwrap();
  }
  assert_eq!(old.try_handoff_to(&next),Ok(3));
  assert_eq!(released.load(Ordering::SeqCst),0,
   "handoff must move, not destroy native/pinned messages");
  let pending=next.close_and_take_pending();
  assert_eq!(released.load(Ordering::SeqCst),0);
  drop(pending);
  assert_eq!(released.load(Ordering::SeqCst),3);
 }
 #[test]
 fn atomic_handoff_preserves_both_fifo_indexes_and_closes_source(){
  let old=TaggedMailbox::new(8);
  let fresh=TaggedMailbox::new(10);
  fresh.try_send_batch(vec![(9,1),(5,2)]).unwrap();
  old.try_send_batch(vec![(2,3),(9,4),(2,5)]).unwrap();
  assert_eq!(old.try_handoff_to(&fresh),Ok(3));
  assert_eq!(old.len(),0);
  assert_eq!(old.try_recv_any(),Err(RecvError::Closed));
  assert_eq!(old.try_send(8,6),Err(SendError::Closed(6)));
  assert_eq!(fresh.try_recv_select(&[2,9]),Ok(Some((9,1))));
  assert_eq!(fresh.try_recv_tag_batch(2,8),Ok(vec![3,5]));
  assert_eq!(fresh.try_recv_any_batch(8),
   Ok(vec![(5,2),(9,4)]));
  assert_eq!(fresh.len(),0);
 }
 #[test]
 fn failed_handoff_preserves_both_mailboxes_and_can_be_retried(){
  let old=TaggedMailbox::new(6);
  let fresh=TaggedMailbox::new(3);
  old.try_send_batch(vec![(1,1),(2,2)]).unwrap();
  fresh.try_send_batch(vec![(5,5),(6,6)]).unwrap();
  assert_eq!(old.try_handoff_to(&fresh),Err(HandoffError::DestinationFull));
  assert_eq!(old.len(),2);
  assert_eq!(fresh.len(),2);
  assert_eq!(fresh.try_recv_any(),Ok(Some((5,5))));
  assert_eq!(old.try_handoff_to(&fresh),Ok(2));
  assert_eq!(fresh.try_recv_any_batch(5),
   Ok(vec![(6,6),(1,1),(2,2)]));
  assert_eq!(old.try_handoff_to(&fresh),Ok(0));
 }
 #[test]
 fn overflow_and_closed_target_reject_handoff_without_changes(){
  let old=TaggedMailbox::new(5);
  let fresh=TaggedMailbox::new(5);
  old.try_send_batch(vec![(1,1),(2,2)]).unwrap();
  {
   let mut state=lock(&fresh.state);
   state.next_sequence=u64::MAX-1;
  }
  assert_eq!(old.try_handoff_to(&fresh),Err(HandoffError::SequenceExhausted));
  assert_eq!(old.len(),2);
  assert_eq!(fresh.len(),0);
  fresh.close();
  assert_eq!(old.try_handoff_to(&fresh),Err(HandoffError::DestinationClosed));
  assert_eq!(old.len(),2);
  assert_eq!(old.try_send(3,3),Ok(()));
  assert_eq!(old.try_handoff_to(&old),Err(HandoffError::SameMailbox));
 }
 #[test]
 fn opposite_direction_handoffs_use_consistent_lock_order(){
  use std::sync::{Arc,Barrier};
  use std::thread;
  let a=Arc::new(TaggedMailbox::new(8));
  let b=Arc::new(TaggedMailbox::new(8));
  a.try_send(1,1).unwrap();
  b.try_send(2,2).unwrap();
  let barrier=Arc::new(Barrier::new(3));
  let spawn=|source:Arc<TaggedMailbox<u64>>,
             target:Arc<TaggedMailbox<u64>>,
             start:Arc<Barrier>|{
   thread::spawn(move||{
    start.wait();
    source.try_handoff_to(&target)
   })
  };
  let first=spawn(Arc::clone(&a),Arc::clone(&b),Arc::clone(&barrier));
  let second=spawn(Arc::clone(&b),Arc::clone(&a),Arc::clone(&barrier));
  barrier.wait();
  let results=[first.join().unwrap(),second.join().unwrap()];
  assert_eq!(results.iter().filter(|value|**value==Ok(1)).count(),1);
  assert_eq!(results.iter().filter(|value|
   **value==Err(HandoffError::DestinationClosed)).count(),1);
  assert_eq!(a.len()+b.len(),2);
 }
 #[test]
 fn close_and_take_pending_preserves_global_order_after_selective_pop(){
  let q=TaggedMailbox::new(8);
  q.try_send_batch(vec![(1,10),(3,20),(2,30),(3,40),(1,50)]).unwrap();
  assert_eq!(q.try_recv_select(&[2,3]),Ok(Some((3,20))));
  assert_eq!(q.close_and_take_pending(),
   vec![(1,10),(2,30),(3,40),(1,50)]);
  assert_eq!(q.len(),0);
  assert_eq!(q.try_recv_any(),Err(RecvError::Closed));
  assert_eq!(q.try_recv_tag(3),Err(RecvError::Closed));
  assert_eq!(q.try_recv_select(&[1,2]),Err(RecvError::Closed));
  assert!(q.close_and_take_pending().is_empty());
  assert_eq!(q.try_send(7,70),Err(SendError::Closed(70)));
 }
 #[test]
 fn close_and_take_pending_drops_guest_messages_after_unlock(){
  use std::sync::{Arc,Weak};
  struct Reenter{
   mailbox:Weak<TaggedMailbox<Reenter>>,
  }
  impl Drop for Reenter{
   fn drop(&mut self){
    if let Some(mailbox)=self.mailbox.upgrade(){
     // If a message destructor runs inside the mailbox lock, this
     // status query would deadlock.
     assert_eq!(mailbox.len(),0);
     assert_eq!(mailbox.available_capacity(),0);
    }
   }
  }
  let q=Arc::new(TaggedMailbox::new(4));
  for tag in 1..=3{
   // Reenter holds a Weak back to this mailbox, so the error type is not
   // formattable without a recursive Debug impl; assert success only.
   assert!(q.try_send(tag,Reenter{mailbox:Arc::downgrade(&q)}).is_ok(),
    "admission must succeed while the queue has capacity");
  }
  let messages=q.close_and_take_pending();
  assert_eq!(messages.len(),3);
  drop(messages);
  assert!(matches!(q.try_recv_any(),Err(RecvError::Closed)));
 }
 #[test]
 fn close_and_take_pending_wakes_selective_waiter(){
  use std::sync::{Arc,mpsc};
  use std::thread;
  let q=Arc::new(TaggedMailbox::new(5));
  let (tx,rx)=mpsc::channel();
  let consumer=Arc::clone(&q);
  let worker=thread::spawn(move||{
   tx.send(()).unwrap();
   consumer.recv_select(&[999],Duration::from_secs(2))
  });
  rx.recv_timeout(Duration::from_secs(1)).unwrap();
  q.try_send(1,8).unwrap();
  assert_eq!(q.close_and_take_pending(),vec![(1,8)]);
  assert_eq!(worker.join().unwrap(),Err(RecvError::Closed));
 }
 #[test]
 fn heap_selected_batch_matches_reference_fifo_with_duplicate_and_missing_tags(){
  let mailbox=TaggedMailbox::new(2048);
  let mut reference=Vec::new();
  for n in 0..1300u64{
   let item=(n%47,n);
   mailbox.try_send(item.0,item.1).unwrap();
   reference.push(item);
  }
  let selected=(0..80u64).map(|n|n%21)
   .chain([999,999,2,2]).collect::<Vec<_>>();
  let expected=reference.iter().copied()
   .filter(|(tag,_)|selected.contains(tag)).collect::<Vec<_>>();
  let actual=mailbox.try_recv_select_batch(&selected,usize::MAX).unwrap();
  assert_eq!(actual,expected);
  let unchanged=reference.into_iter()
   .filter(|(tag,_)|!selected.contains(tag)).collect::<Vec<_>>();
  assert_eq!(mailbox.try_recv_any_batch(usize::MAX),Ok(unchanged));
 }
 #[test]
 fn selected_batch_with_one_or_zero_tags_matches_single_tag_receive(){
  let mailbox=TaggedMailbox::new(8);
  mailbox.try_send_batch(vec![(1,10),(2,20),(1,30),(3,40)]).unwrap();
  assert_eq!(mailbox.try_recv_select_batch(&[],usize::MAX),
   Ok(Vec::new()));
  assert_eq!(mailbox.try_recv_select_batch(&[1,1,1],usize::MAX),
   Ok(vec![(1,10),(1,30)]));
  assert_eq!(mailbox.try_recv_tag(2),Ok(Some(20)));
  assert_eq!(mailbox.try_recv_any(),Ok(Some((3,40))));
 }
 #[test]
 fn selective_any_of_tags_follows_global_fifo_and_preserves_unmatched(){
  let mailbox=TaggedMailbox::new(16);
  mailbox.try_send_batch(vec![
   (9,10),(5,20),(2,30),(9,40),(5,50),(2,60),(1,70)
  ]).unwrap();
  assert_eq!(mailbox.try_recv_select(&[2,5]),Ok(Some((5,20))));
  assert_eq!(mailbox.try_recv_select(&[2,5,2]),Ok(Some((2,30))));
  assert_eq!(mailbox.try_recv_select_batch(&[2,5],8),
   Ok(vec![(5,50),(2,60)]));
  assert_eq!(mailbox.try_recv_any_batch(5),
   Ok(vec![(9,10),(9,40),(1,70)]));
  assert_eq!(mailbox.try_recv_select(&[5,2]),Ok(None));
  assert_eq!(mailbox.try_recv_select(&[]),Ok(None));
  assert_eq!(mailbox.recv_select(&[],Duration::ZERO),Err(RecvError::Timeout));
 }
 #[test]
 fn selective_any_of_tags_uses_earliest_seq_not_tag_priority(){
  let q=TaggedMailbox::new(20);
  q.try_send_batch(vec![(100,1),(9,2),(4,3),(9,4),(4,5)]).unwrap();
  assert_eq!(q.try_recv_select(&[4,9]),Ok(Some((9,2))));
  assert_eq!(q.try_recv_select(&[9,4]),Ok(Some((4,3))));
  assert_eq!(q.try_recv_select(&[4,9]),Ok(Some((9,4))));
  assert_eq!(q.try_recv_any_batch(3),Ok(vec![(100,1),(4,5)]));
 }
 #[test]
 fn waiting_any_of_tags_wakes_for_matching_batch_or_close(){
  use std::sync::Arc;
  use std::thread;
  use std::sync::mpsc;
  let q=Arc::new(TaggedMailbox::new(8));
  let (tx,rx)=mpsc::channel();
  let reader=Arc::clone(&q);
  let worker=thread::spawn(move||{
   tx.send(()).unwrap();
   reader.recv_select(&[11,27],Duration::from_secs(3))
  });
  rx.recv_timeout(Duration::from_secs(1)).unwrap();
  q.try_send_batch(vec![(1,100),(27,200),(11,300)]).unwrap();
  assert_eq!(worker.join().unwrap(),Ok((27,200)));
  assert_eq!(q.try_recv_any_batch(3),Ok(vec![(1,100),(11,300)]));
  let (tx,rx)=mpsc::channel();
  let reader=Arc::clone(&q);
  let worker=thread::spawn(move||{
   tx.send(()).unwrap();
   reader.recv_select(&[11,27],Duration::from_secs(3))
  });
  rx.recv_timeout(Duration::from_secs(1)).unwrap();
  q.close();
  assert_eq!(worker.join().unwrap(),Err(RecvError::Closed));
  assert_eq!(q.try_recv_select(&[11]),Err(RecvError::Closed));
 }
 #[test]
 fn tagged_mailbox_headroom_tracks_capacity_and_close(){
  let q=TaggedMailbox::new(3);
  assert_eq!(q.available_capacity(),3);
  q.try_send_batch(vec![(1,10),(2,20)]).unwrap();
  assert_eq!(q.available_capacity(),1);
  assert_eq!(q.try_recv_tag(1),Ok(Some(10)));
  assert_eq!(q.available_capacity(),2);
  q.close();
  assert_eq!(q.available_capacity(),0);
  assert_eq!(q.try_recv_any(),Ok(Some((2,20))));
 }
 #[test]
 fn atomic_tagged_batch_preserves_global_and_per_tag_fifo(){
  let q=TaggedMailbox::new(8);
  q.try_send_batch(vec![(1,10),(2,20),(1,30),(3,40)])
   .unwrap();
  assert_eq!(q.try_recv_tag(1),Ok(Some(10)));
  assert_eq!(q.try_recv_any_batch(3),
   Ok(vec![(2,20),(1,30),(3,40)]));
  q.try_send_batch(vec![(2,50),(2,60),(1,70)]).unwrap();
  assert_eq!(q.try_recv_tag_batch(2,3),Ok(vec![50,60]));
  assert_eq!(q.try_recv_any(),Ok(Some((1,70))));
 }
 #[test]
 fn full_tagged_batch_rejection_keeps_indexes_and_messages_unchanged(){
  let q=TaggedMailbox::new(3);
  q.try_send(9,1).unwrap();
  let before=lock(&q.state).next_sequence;
  let rejected=q.try_send_batch(vec![(2,2),(2,3),(4,4)]);
  assert_eq!(rejected,Err(SendBatchError::Full(
   vec![(2,2),(2,3),(4,4)])));
  assert_eq!(lock(&q.state).next_sequence,before);
  assert_eq!(q.len(),1);
  assert_eq!(q.try_recv_any(),Ok(Some((9,1))));
  assert_eq!(q.try_recv_any(),Ok(None));
 }
 #[test]
 fn sequence_exhaustion_rejects_whole_batch_without_mutating_queue(){
  let q=TaggedMailbox::new(10);
  {
   let mut state=lock(&q.state);
   state.next_sequence=u64::MAX-1;
  }
  assert_eq!(q.try_send_batch(vec![(1,10),(2,20)]),
   Err(SendBatchError::SequenceExhausted(
    vec![(1,10),(2,20)])));
  assert_eq!(q.len(),0);
  assert_eq!(lock(&q.state).next_sequence,u64::MAX-1);
  q.try_send_batch(vec![(3,30)]).unwrap();
  assert_eq!(q.try_recv_any(),Ok(Some((3,30))));
  assert_eq!(q.try_send_batch(vec![(4,40)]),
   Err(SendBatchError::SequenceExhausted(vec![(4,40)])));
 }
 #[test]
 fn closed_tagged_batch_returns_original_messages_without_copying(){
  let q=TaggedMailbox::new(3);
  q.close();
  let items=vec![(1,String::from("a")),(2,String::from("b"))];
  assert_eq!(q.try_send_batch(items),Err(SendBatchError::Closed(
   vec![(1,String::from("a")),(2,String::from("b"))]
  )));
  assert_eq!(q.try_send_batch(Vec::new()),Ok(()));
 }
 #[test]
 fn intrusive_tag_indexes_survive_alternating_selective_and_global_removals(){
  let q=TaggedMailbox::new(128);
  let inserted=(0..80).map(|value|((value%7) as Tag,value))
   .collect::<Vec<_>>();
  q.try_send_batch(inserted.clone()).unwrap();
  let mut remaining=inserted;
  for step in 0..42{
   if step%2==0{
    let tag=(step%7) as Tag;
    let expected=remaining.iter().position(|(t,_)|*t==tag);
    if let Some(index)=expected{
     let (_,value)=remaining.remove(index);
     assert_eq!(q.try_recv_tag(tag),Ok(Some(value)));
    }else{
     assert_eq!(q.try_recv_tag(tag),Ok(None));
    }
   }else{
    let expected=remaining.remove(0);
    assert_eq!(q.try_recv_any(),Ok(Some(expected)));
   }
   let state=lock(&q.state);
   assert_eq!(state.nodes.len(),remaining.len());
   assert_eq!(state.by_tag.values().map(|list|list.len).sum::<usize>(),
    remaining.len());
   assert_eq!(state.first.is_none(),remaining.is_empty());
  }
  for expected in remaining{
   assert_eq!(q.try_recv_any(),Ok(Some(expected)));
  }
  assert_eq!(q.len(),0);
  assert!(lock(&q.state).by_tag.is_empty());
 }
 #[test]
 fn indexed_fifo_matches_reference_model_under_mixed_traffic(){
  let queue=TaggedMailbox::new(128);
  let mut reference=Vec::<(Tag,u64)>::new();
  let mut seed=0x79b9_1234_abcd_ef01u64;
  let mut value=0u64;
  for _ in 0..6000{
   // Fixed seed: deterministic, reproducible stress without depending
   // on rand or on the randomized HashMap iteration order.
   seed^=seed<<13;
   seed^=seed>>7;
   seed^=seed<<17;
   let tag=(seed>>11)%29;
   match seed%4{
    0 if reference.len()<128=>{
     queue.try_send(tag,value).unwrap();
     reference.push((tag,value));
     value+=1;
    }
    1=>{
     let expected=if reference.is_empty(){None}
      else{Some(reference.remove(0))};
     assert_eq!(queue.try_recv_any(),Ok(expected));
    }
    2=>{
     let found=reference.iter().position(|(t,_)|*t==tag);
     let expected=found.map(|index|reference.remove(index).1);
     assert_eq!(queue.try_recv_tag(tag),Ok(expected));
    }
    _=>{
     let count=1+(seed as usize%3);
     let items=(0..count).map(|index|(
      (tag+index as u64)%29,value+index as u64
     )).collect::<Vec<_>>();
     if count<=128-reference.len(){
      queue.try_send_batch(items.clone()).unwrap();
      reference.extend(items);
      value+=count as u64;
     }else{
      assert_eq!(queue.try_send_batch(items.clone()),
       Err(SendBatchError::Full(items)));
     }
    }
   }
   let state=lock(&queue.state);
   assert_eq!(state.nodes.len(),reference.len());
   assert_eq!(state.by_tag.values().map(|list|list.len).sum::<usize>(),
    reference.len());
   assert_eq!(state.first.is_none(),reference.is_empty());
   if let Some(first)=reference.first(){
    let slot=state.first.unwrap();
    let node=state.nodes.get(slot).unwrap();
    assert_eq!((node.tag,node.value.as_ref().copied().unwrap()),*first);
   }
  }
  for expected in reference{
   assert_eq!(queue.try_recv_any(),Ok(Some(expected)));
  }
  assert!(lock(&queue.state).by_tag.is_empty());
 }
 #[test]
 fn waiting_selective_receivers_wake_after_atomic_batch_or_close(){
  use std::sync::Arc;
  use std::thread;
  use std::sync::mpsc;
  let queue=Arc::new(TaggedMailbox::new(16));
  let (started,ready)=mpsc::channel();
  let waiter=Arc::clone(&queue);
  let waiting=thread::spawn(move||{
   started.send(()).unwrap();
   waiter.recv_tag(19,Duration::from_secs(3))
  });
  ready.recv_timeout(Duration::from_secs(1)).unwrap();
  queue.try_send_batch(vec![(5,10),(19,20),(5,30)]).unwrap();
  assert_eq!(waiting.join().unwrap(),Ok(20));
  assert_eq!(queue.try_recv_any_batch(2),Ok(vec![(5,10),(5,30)]));
  let (started,ready)=mpsc::channel();
  let waiter=Arc::clone(&queue);
  let waiting=thread::spawn(move||{
   started.send(()).unwrap();
   waiter.recv_tag(27,Duration::from_secs(3))
  });
  ready.recv_timeout(Duration::from_secs(1)).unwrap();
  queue.close();
  assert_eq!(waiting.join().unwrap(),Err(RecvError::Closed));
 }
 #[test]
 fn per_tag_head_and_tail_recover_after_emptying_and_reinserting(){
  let q=TaggedMailbox::new(5);
  q.try_send_batch(vec![(42,1),(7,2),(42,3)]).unwrap();
  assert_eq!(q.try_recv_tag_batch(42,2),Ok(vec![1,3]));
  assert!(!lock(&q.state).by_tag.contains_key(&42));
  q.try_send(42,4).unwrap();
  q.try_send(42,5).unwrap();
  assert_eq!(q.try_recv_any(),Ok(Some((7,2))));
  assert_eq!(q.try_recv_tag(42),Ok(Some(4)));
  assert_eq!(q.try_recv_any(),Ok(Some((42,5))));
  assert!(lock(&q.state).by_tag.is_empty());
 }
 #[test]
 fn ordered_selective_receive(){
  let q=TaggedMailbox::new(3);
  q.try_send(1,"a").unwrap();
  q.try_send(2,"b").unwrap();
  q.try_send(1,"c").unwrap();
  assert_eq!(q.try_send(2,"d"),Err(SendError::Full("d")));
  assert_eq!(q.recv_tag(2,Duration::ZERO),Ok("b"));
  assert_eq!(q.recv_any(Duration::ZERO),Ok((1,"a")));
  assert_eq!(q.recv_any(Duration::ZERO),Ok((1,"c")));
 }
 #[test]
 fn removes_midqueue_by_tag_without_losing_global_order(){
  let q=TaggedMailbox::new(512);
  for i in 0..256{
   q.try_send((i%5) as Tag,i).unwrap();
  }
  for i in (1..256).step_by(5){
   assert_eq!(q.recv_tag(1,Duration::ZERO),Ok(i));
  }
  let rest=(0..256).filter(|i|i%5!=1).collect::<Vec<_>>();
  for expected in rest{
   assert_eq!(q.recv_any(Duration::ZERO),
    Ok(((expected%5) as Tag,expected)));
  }
  assert_eq!(q.len(),0);
  assert!(q.is_empty());
 }
 #[test]
 fn tag_queue_is_fifo_after_global_pop_and_reinsertion(){
  let q=TaggedMailbox::new(3);
  q.try_send(9,1).unwrap();
  q.try_send(2,2).unwrap();
  q.try_send(9,3).unwrap();
  assert_eq!(q.recv_any(Duration::ZERO),Ok((9,1)));
  q.try_send(9,4).unwrap();
  assert_eq!(q.recv_tag(9,Duration::ZERO),Ok(3));
  assert_eq!(q.recv_any(Duration::ZERO),Ok((2,2)));
  assert_eq!(q.recv_tag(9,Duration::ZERO),Ok(4));
 }
 #[test]
 fn nonblocking_and_batched_receive_keep_tag_and_global_fifo(){
  let queue=TaggedMailbox::new(7);
  assert_eq!(queue.try_recv_any(),Ok(None));
  for (tag,message) in [(1,10),(2,20),(1,30),(3,40),(2,50),(1,60)]{
   queue.try_send(tag,message).unwrap();
  }
  assert_eq!(queue.try_recv_tag_batch(1,2),Ok(vec![10,30]));
  assert_eq!(queue.try_recv_any_batch(3),
   Ok(vec![(2,20),(3,40),(2,50)]));
  assert_eq!(queue.try_recv_tag(1),Ok(Some(60)));
  assert_eq!(queue.try_recv_any(),Ok(None));
  assert_eq!(queue.len(),0);
  assert_eq!(queue.try_recv_any_batch(0),Ok(Vec::new()));
  queue.close();
  assert_eq!(queue.try_recv_tag_batch(1,4),Err(RecvError::Closed));
  assert_eq!(queue.try_recv_any(),Err(RecvError::Closed));
 }
 #[test]
 fn close_wakes_waiters_and_drains_existing_messages(){
  let q=TaggedMailbox::new(1);
  q.try_send(7,11).unwrap();
  q.close();
  assert_eq!(q.try_send(7,12),Err(SendError::Closed(12)));
  assert_eq!(q.recv_any(Duration::ZERO),Ok((7,11)));
  assert_eq!(q.recv_any(Duration::ZERO),Err(RecvError::Closed));
  assert_eq!(q.recv_tag(7,Duration::ZERO),Err(RecvError::Closed));
 }

 #[test]
 fn tagged_mailbox_slab_shrinks_after_burst() {
  let q: TaggedMailbox<u64, u64> = TaggedMailbox::new(1024);
  for i in 0..512u64 {
   assert!(q.try_send(i % 64, i).is_ok());
  }
  assert_eq!(q.len(), 512);
  for i in 0..512u64 {
   assert_eq!(q.try_recv_any().unwrap(), Some((i % 64, i)));
  }
  assert_eq!(q.len(), 0);
  {
   let inner = q.state.lock().unwrap();
   assert!(inner.nodes.slots.capacity() <= 64, "slots did not shrink: {}", inner.nodes.slots.capacity());
   assert!(inner.nodes.free.capacity() <= 64, "free list did not shrink: {}", inner.nodes.free.capacity());
   assert!(inner.by_tag.capacity() <= 64, "by_tag did not shrink: {}", inner.by_tag.capacity());
  }
  assert!(q.try_send(7, 777).is_ok());
  assert_eq!(q.try_recv_tag(7).unwrap(), Some(777));
  assert_eq!(q.len(), 0);
 }

 #[test]
 fn tagged_mailbox_multi_tag_waiters_wake_only_matching_tag() {
  use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
  let q: Arc<TaggedMailbox<u64, u64>> = Arc::new(TaggedMailbox::new(64));
  let woke_10 = Arc::new(AtomicBool::new(false));
  let woke_20 = Arc::new(AtomicBool::new(false));

  let q1 = Arc::clone(&q);
  let w1 = Arc::clone(&woke_10);
  let t1 = std::thread::spawn(move || {
   let v = q1.recv_tag(10, Duration::from_secs(5)).unwrap();
   w1.store(true, Ordering::Release);
   v
  });

  let q2 = Arc::clone(&q);
  let w2 = Arc::clone(&woke_20);
  let t2 = std::thread::spawn(move || {
   let v = q2.recv_tag(20, Duration::from_secs(5)).unwrap();
   w2.store(true, Ordering::Release);
   v
  });

  // Wait until both waiters are parked on their respective tags.
  let deadline = Instant::now() + Duration::from_secs(2);
  while Instant::now() < deadline {
   let parked = q.state.lock().unwrap().waiters;
   if parked >= 2 { break; }
   std::thread::sleep(Duration::from_millis(1));
  }

  // Sending tag 20 must wake ONLY tag 20's waiter; tag 10's waiter must stay blocked.
  q.try_send(20, 2002).unwrap();
  assert_eq!(t2.join().unwrap(), 2002);
  assert!(woke_20.load(Ordering::Acquire));
  std::thread::sleep(Duration::from_millis(15));
  assert!(!woke_10.load(Ordering::Acquire), "unmatched tag 10 waiter must remain parked");

  // Now send tag 10 -> tag 10 waiter wakes and receives exact value.
  q.try_send(10, 1001).unwrap();
  assert_eq!(t1.join().unwrap(), 1001);
  assert!(woke_10.load(Ordering::Acquire));
 }
}
