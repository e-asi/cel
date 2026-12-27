//! Credit-gated Actor transport ingress for bounded cel-wire envelopes.
//! Must be driven by ReadEvent messages from a TcpReadReactor constructed
//! with bind_credit_controlled. A downstream Actor's mailbox is the
//! backpressure boundary; no external effect executes in this adapter.
use std::collections::{HashMap,HashSet,VecDeque};
use std::sync::Arc;
use std::time::{Duration,Instant};
use cel_app::VersionedActorRef;
use cel_runtime::{ActorRef,SendError};
use cel_wire::{WireEnvelope,WireRegistry};
use crate::read_reactor::{ReadError,ReadEvent,ReadHandle};
use crate::wire_frames::{WireDecoder,self};
use crate::wire_routed::{RoutedWire,WireReplyPort,ReplyError};
use crate::routed_inbox::RoutedWireInbox;
use crate::wire_replies::ReplyStatus;
use crate::wire_response::{WireResponseRegistry,ResponseError};
use cel_schema::Value;
const DEFAULT_PER_CONNECTION_BYTES:usize=2*cel_wire::MAX_FRAME;
const DEFAULT_TOTAL_QUEUED_BYTES:usize=32*cel_wire::MAX_FRAME;
const DEFAULT_TOTAL_INCOMPLETE_BYTES:usize=16*cel_wire::MAX_FRAME;

#[derive(Debug)]
pub enum Error{
 UnknownConnection,DuplicateConnection,Capacity,Frame(wire_frames::Error),
 Reactor(ReadError),DownstreamClosed,PartialFrameTimeout,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Admission{Armed,Backpressured,Closed}
struct Session{
 decoder:WireDecoder,
 pending:VecDeque<(WireEnvelope,usize)>,
 queued_bytes:usize,
 incomplete_bytes:usize,
 partial_started:Option<Instant>,
 handshake_started:Option<Instant>,
 /// True iff exactly one explicit read credit has been admitted since
 /// the preceding Accepted/Data event.
 credit_outstanding:bool,
 closed:bool,
}
#[derive(Clone)]
pub(crate) enum Sink{
 Mailbox(ActorRef<WireEnvelope>),
 Versioned(VersionedActorRef,Arc<WireRegistry>),
 Routed(ActorRef<RoutedWire>,ReadHandle),
 RoutedInbox(Arc<RoutedWireInbox>,ReadHandle),
 VersionedRouted(VersionedActorRef,Arc<WireRegistry>,ReadHandle,Arc<WireResponseRegistry>),
}
impl Sink{
 fn try_send(&self,connection:u64,frame:WireEnvelope,bytes:usize)
 ->Result<(),SendError<WireEnvelope>>{
  match self{
   Self::Mailbox(actor)=>actor.try_send(frame),
   Self::Versioned(actor,registry)=>actor.try_send_wire(frame,Arc::clone(registry)),
   Self::Routed(actor,handle)=>{
    let port=WireReplyPort::for_request(handle.clone(),connection,&frame);
    let message=RoutedWire{connection,envelope:frame,reply_port:port};
    actor.try_send(message).map_err(|error|match error{
     SendError::Full(message)=>SendError::Full(message.envelope),
     SendError::Closed(message)=>SendError::Closed(message.envelope),
     SendError::RuntimeStopped(message)=>SendError::RuntimeStopped(message.envelope),
    })
   }
   Self::RoutedInbox(inbox,handle)=>{
    let port=WireReplyPort::for_request(handle.clone(),connection,&frame);
    inbox.try_push(RoutedWire{connection,envelope:frame,reply_port:port},bytes)
     .map_err(|error|match error{
      SendError::Full(message)=>SendError::Full(message.envelope),
      SendError::Closed(message)=>SendError::Closed(message.envelope),
      SendError::RuntimeStopped(message)=>SendError::RuntimeStopped(message.envelope),
     })
   }
   Self::VersionedRouted(actor,registry,handle,responses)=>{
    let port=WireReplyPort::for_request(handle.clone(),connection,&frame);
    let client_version=frame.schema_version;
    let actor_type=frame.actor_type_id;
    let responses=Arc::clone(responses);
    actor.try_send_wire_with_versioned_callback(
     frame,Arc::clone(registry),move|outcome|{
      let (status,value)=match outcome{
       Ok((executed,value))=>match responses.adapt(
        actor_type,executed,client_version,value
       ){
        Ok(converted)=>(ReplyStatus::Ok,converted),
        Err(ResponseError::MissingAdapter)=>
         (ReplyStatus::ResponseSchemaMismatch,Value::Null),
        Err(_)=>(ReplyStatus::GuestFailure,Value::Null),
       },
       Err(_)=>(ReplyStatus::GuestFailure,Value::Null),
      };
      if let Err(ReplyError::Encode(_))=port.send(status,value){
       // Guest work MAY already be committed. A failed canonical
       // response encode has not reached the Reactor; the reply-port
       // one-shot flag resets, allowing a tiny terminal error frame.
       let _=port.send(ReplyStatus::GuestFailure,Value::Null);
      }
     }
    )
   }
  }
 }
}
/// An atomic snapshot under the ingress mutex, not a globally
/// synchronized cross-Actor transaction.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct IngressStats{
 pub connections:usize,
 pub pending_closes:usize,
 pub pending_frames:usize,
 pub pending_decoded_bytes:usize,
 pub incomplete_frame_bytes:usize,
 pub max_pending_decoded_bytes:usize,
 pub max_incomplete_frame_bytes:usize,
 pub expired_partial_frames:u64,
 pub expired_handshakes:u64,
}
pub(crate) struct SharedIngressQuota{
 pub sessions:std::sync::atomic::AtomicUsize,
 pub queued_bytes:std::sync::atomic::AtomicUsize,
 pub incomplete_bytes:std::sync::atomic::AtomicUsize,
}

#[repr(align(64))]
pub(crate) struct AlignedIngressShard(pub std::sync::Mutex<WireIngress>);

/// 16-way `CachePadded` sharded WireIngress (#37): eliminates the single `Arc<Mutex<WireIngress>>`
/// bottleneck across connections while enforcing exact global session and byte budgets atomically.
pub struct ShardedWireIngress{
 shards:Box<[AlignedIngressShard]>,
 quota:Arc<SharedIngressQuota>,
 max_total_bytes:usize,
 max_incomplete_bytes:usize,
}

impl ShardedWireIngress{
 const SHARDS:usize=16;

 pub(crate) fn from_template(template:WireIngress)->Self{
  let quota=Arc::new(SharedIngressQuota{
   sessions:std::sync::atomic::AtomicUsize::new(0),
   queued_bytes:std::sync::atomic::AtomicUsize::new(0),
   incomplete_bytes:std::sync::atomic::AtomicUsize::new(0),
  });
  let max_total_bytes=template.max_total_bytes;
  let max_incomplete_bytes=template.max_incomplete_bytes;
  let shards=(0..Self::SHARDS).map(|_|{
   let mut w=WireIngress{
    handle:template.handle.clone(),
    downstream:template.downstream.clone(),
    sessions:HashMap::new(),
    close_pending:HashSet::new(),
    max_sessions:template.max_sessions,
    max_pending:template.max_pending,
    max_connection_bytes:template.max_connection_bytes,
    max_total_bytes:template.max_total_bytes,
    queued_bytes:0,
    max_incomplete_bytes:template.max_incomplete_bytes,
    incomplete_bytes:0,
    partial_timeout:template.partial_timeout,
    handshake_timeout:template.handshake_timeout,
    expired_frames:0,
    expired_handshakes:0,
    shared_quota:Some(Arc::clone(&quota)),
   };
   let _=&mut w;
   AlignedIngressShard(std::sync::Mutex::new(w))
  }).collect::<Vec<_>>().into_boxed_slice();
  Self{shards,quota,max_total_bytes,max_incomplete_bytes}
 }

 #[inline(always)]
 fn shard_for(&self,conn:u64)->&std::sync::Mutex<WireIngress>{
  &self.shards[(conn as usize)&(Self::SHARDS-1)].0
 }

 pub fn on_event(&self,event:ReadEvent)->Result<(Admission,bool),Error>{
  let conn=match &event{
   ReadEvent::Accepted{connection,..}|ReadEvent::Data{connection,..}|ReadEvent::Closed{connection,..}=>*connection,
  };
  let mut guard=self.shard_for(conn).lock().unwrap_or_else(|e|e.into_inner());
  let res=guard.on_event(event)?;
  let notify=guard.needs_retry()||guard.next_timeout_delay().is_some();
  Ok((res,notify))
 }

 pub fn needs_retry(&self)->bool{
  self.shards.iter().any(|s|s.0.lock().unwrap_or_else(|e|e.into_inner()).needs_retry())
 }

 pub fn next_timeout_delay(&self)->Option<Duration>{
  self.shards.iter().filter_map(|s|{
   s.0.lock().unwrap_or_else(|e|e.into_inner()).next_timeout_delay()
  }).min()
 }

 pub fn retry_all(&self)->Result<usize,Error>{
  let mut total_blocked=0usize;
  let mut first_err=None;
  for s in self.shards.iter(){
   match s.0.lock().unwrap_or_else(|e|e.into_inner()).retry_all(){
    Ok(b)=>total_blocked+=b,
    Err(e)=>{if first_err.is_none(){first_err=Some(e);}}
   }
  }
  if let Some(e)=first_err{Err(e)}else{Ok(total_blocked)}
 }

 pub fn connections(&self)->usize{
  self.quota.sessions.load(std::sync::atomic::Ordering::Acquire)
 }

 pub fn stats(&self)->IngressStats{
  let mut out=IngressStats{
   connections:0,
   pending_closes:0,
   pending_frames:0,
   pending_decoded_bytes:0,
   incomplete_frame_bytes:0,
   max_pending_decoded_bytes:self.max_total_bytes,
   max_incomplete_frame_bytes:self.max_incomplete_bytes,
   expired_partial_frames:0,
   expired_handshakes:0,
  };
  for s in self.shards.iter(){
   let st=s.0.lock().unwrap_or_else(|e|e.into_inner()).stats();
   out.connections+=st.connections;
   out.pending_closes+=st.pending_closes;
   out.pending_frames+=st.pending_frames;
   out.pending_decoded_bytes+=st.pending_decoded_bytes;
   out.incomplete_frame_bytes+=st.incomplete_frame_bytes;
   out.expired_partial_frames=out.expired_partial_frames.saturating_add(st.expired_partial_frames);
   out.expired_handshakes=out.expired_handshakes.saturating_add(st.expired_handshakes);
  }
  out
 }

 pub fn clear_after_shutdown(&self){
  for s in self.shards.iter(){
   s.0.lock().unwrap_or_else(|e|e.into_inner()).clear_after_shutdown();
  }
 }
}

pub struct WireIngress{
 handle:ReadHandle,
 downstream:Sink,
 sessions:HashMap<u64,Session>,
 close_pending:HashSet<u64>,
 max_sessions:usize,
 max_pending:usize,
 max_connection_bytes:usize,
 max_total_bytes:usize,
 queued_bytes:usize,
 max_incomplete_bytes:usize,
 incomplete_bytes:usize,
 partial_timeout:Duration,
 handshake_timeout:Duration,
 expired_frames:u64,
 expired_handshakes:u64,
 shared_quota:Option<Arc<SharedIngressQuota>>,
}
impl WireIngress{
 pub fn new(
  handle:ReadHandle,downstream:ActorRef<WireEnvelope>,
  max_sessions:usize,max_pending_per_connection:usize
 )->Result<Self,Error>{
  if max_sessions==0||max_pending_per_connection==0{
   return Err(Error::Capacity);
  }
  Ok(Self{
   handle,downstream:Sink::Mailbox(downstream),sessions:HashMap::new(),
   close_pending:HashSet::new(),
   max_sessions,max_pending:max_pending_per_connection,
   max_connection_bytes:DEFAULT_PER_CONNECTION_BYTES,
   max_total_bytes:DEFAULT_TOTAL_QUEUED_BYTES,queued_bytes:0,
   max_incomplete_bytes:DEFAULT_TOTAL_INCOMPLETE_BYTES,incomplete_bytes:0,
   partial_timeout:Duration::from_secs(10),expired_frames:0,
   handshake_timeout:Duration::from_secs(15),expired_handshakes:0,shared_quota:None,
  })
 }
 /// Direct path into a versioned hot-upgradable Actor. The captured
 /// WireRegistry is used only when the Actor handles the message, under
 /// the same state lock that serializes schema migrations.
 pub fn new_versioned(
  handle:ReadHandle,downstream:VersionedActorRef,
  registry:Arc<WireRegistry>,
  max_sessions:usize,max_pending_per_connection:usize
 )->Result<Self,Error>{
  if max_sessions==0||max_pending_per_connection==0{
   return Err(Error::Capacity);
  }
  Ok(Self{
   handle,downstream:Sink::Versioned(downstream,registry),
   sessions:HashMap::new(),close_pending:HashSet::new(),max_sessions,max_pending:max_pending_per_connection,
   max_connection_bytes:DEFAULT_PER_CONNECTION_BYTES,
   max_total_bytes:DEFAULT_TOTAL_QUEUED_BYTES,queued_bytes:0,
   max_incomplete_bytes:DEFAULT_TOTAL_INCOMPLETE_BYTES,incomplete_bytes:0,
   partial_timeout:Duration::from_secs(10),expired_frames:0,
   handshake_timeout:Duration::from_secs(15),expired_handshakes:0,shared_quota:None,
  })
 }
 /// Route bounded Wire requests together with a reply capability for
 /// the original accepted socket. All fields are owned and Send-safe.
 pub fn new_routed(
  handle:ReadHandle,downstream:ActorRef<RoutedWire>,
  max_sessions:usize,max_pending_per_connection:usize
 )->Result<Self,Error>{
  if max_sessions==0||max_pending_per_connection==0{return Err(Error::Capacity);}
  Ok(Self{
   downstream:Sink::Routed(downstream,handle.clone()),handle,
   sessions:HashMap::new(),close_pending:HashSet::new(),
   max_sessions,max_pending:max_pending_per_connection,
   max_connection_bytes:DEFAULT_PER_CONNECTION_BYTES,
   max_total_bytes:DEFAULT_TOTAL_QUEUED_BYTES,queued_bytes:0,
   max_incomplete_bytes:DEFAULT_TOTAL_INCOMPLETE_BYTES,incomplete_bytes:0,
   partial_timeout:Duration::from_secs(10),expired_frames:0,
   handshake_timeout:Duration::from_secs(15),expired_handshakes:0,shared_quota:None,
  })
 }
 /// Push decoded same-connection requests into a bounded Host inbox,
 /// not a Guest/Actor callback. On full, the upstream per-connection FIFO
 /// retains the original WireEnvelope and pauses future TCP read credits.
 pub fn new_routed_inbox(
  handle:ReadHandle,inbox:Arc<RoutedWireInbox>,
  max_sessions:usize,max_pending_per_connection:usize
 )->Result<Self,Error>{
  if max_sessions==0||max_pending_per_connection==0{return Err(Error::Capacity);}
  Ok(Self{
   downstream:Sink::RoutedInbox(inbox,handle.clone()),handle,
   sessions:HashMap::new(),close_pending:HashSet::new(),
   max_sessions,max_pending:max_pending_per_connection,
   max_connection_bytes:DEFAULT_PER_CONNECTION_BYTES,
   max_total_bytes:DEFAULT_TOTAL_QUEUED_BYTES,queued_bytes:0,
   max_incomplete_bytes:DEFAULT_TOTAL_INCOMPLETE_BYTES,incomplete_bytes:0,
   partial_timeout:Duration::from_secs(10),expired_frames:0,
   handshake_timeout:Duration::from_secs(15),expired_handshakes:0,shared_quota:None,
  })
 }
 /// Directly invoke a hot-upgradable Actor AND send its result to the
 /// source connection without blocking the Actor scheduler.
 pub fn new_versioned_routed(
  handle:ReadHandle,actor:VersionedActorRef,registry:Arc<WireRegistry>,
  max_sessions:usize,max_pending_per_connection:usize
 )->Result<Self,Error>{
  Self::new_versioned_routed_with_responses(
   handle,actor,registry,Arc::new(WireResponseRegistry::new()),
   max_sessions,max_pending_per_connection
  )
 }
 pub fn new_versioned_routed_with_responses(
  handle:ReadHandle,actor:VersionedActorRef,registry:Arc<WireRegistry>,
  responses:Arc<WireResponseRegistry>,
  max_sessions:usize,max_pending_per_connection:usize
 )->Result<Self,Error>{
  if max_sessions==0||max_pending_per_connection==0{return Err(Error::Capacity);}
  Ok(Self{
   downstream:Sink::VersionedRouted(actor,registry,handle.clone(),responses),handle,
   sessions:HashMap::new(),close_pending:HashSet::new(),
   max_sessions,max_pending:max_pending_per_connection,
   max_connection_bytes:DEFAULT_PER_CONNECTION_BYTES,
   max_total_bytes:DEFAULT_TOTAL_QUEUED_BYTES,queued_bytes:0,
   max_incomplete_bytes:DEFAULT_TOTAL_INCOMPLETE_BYTES,incomplete_bytes:0,
   partial_timeout:Duration::from_secs(10),expired_frames:0,
   handshake_timeout:Duration::from_secs(15),expired_handshakes:0,shared_quota:None,
  })
 }
 /// Configure the maximum count of decoded queued Wire BYTES.
 /// Incomplete frame decoder storage is tracked separately.
 pub fn with_memory_limits(
  mut self,per_connection_bytes:usize,total_bytes:usize
 )->Result<Self,Error>{
  if per_connection_bytes==0||total_bytes==0||
     per_connection_bytes>total_bytes||!self.sessions.is_empty(){
   return Err(Error::Capacity);
  }
  self.max_connection_bytes=per_connection_bytes;
  self.max_total_bytes=total_bytes;
  Ok(self)
 }
 pub fn with_incomplete_limit(mut self,max_bytes:usize)->Result<Self,Error>{
  if max_bytes==0||!self.sessions.is_empty(){return Err(Error::Capacity);}
  self.max_incomplete_bytes=max_bytes;
  Ok(self)
 }
 /// A fixed frame deadline since first incomplete bytes; trickle
 /// progress does NOT extend this deadline.
 pub fn with_partial_timeout(mut self,timeout:Duration)->Result<Self,Error>{
  if timeout.is_zero()||!self.sessions.is_empty(){return Err(Error::Capacity);}
  self.partial_timeout=timeout;Ok(self)
 }
 pub fn expired_frames(&self)->u64{self.expired_frames}
 pub fn expired_handshakes(&self)->u64{self.expired_handshakes}
 /// Maximum time a peer may hold an accepted socket without completing
 /// a first authenticated-schema Wire frame. Credits are independent.
 pub fn with_handshake_timeout(mut self,timeout:Duration)->Result<Self,Error>{
  if timeout.is_zero()||!self.sessions.is_empty(){return Err(Error::Capacity);}
  self.handshake_timeout=timeout;Ok(self)
 }
 pub fn next_handshake_deadline(&self)->Option<Instant>{
  self.sessions.values().filter_map(|s|
   s.handshake_started.and_then(|at|at.checked_add(self.handshake_timeout))
  ).min()
 }
 pub fn next_timeout_delay(&self)->Option<Duration>{
  let earliest=match (self.next_partial_deadline(),self.next_handshake_deadline()){
   (Some(a),Some(b))=>Some(a.min(b)),
   (Some(a),None)|(None,Some(a))=>Some(a),
   (None,None)=>None,
  };
  earliest.map(|deadline|deadline.saturating_duration_since(Instant::now()))
 }
 pub fn expire_handshakes(&mut self,now:Instant)->usize{
  let expired:Vec<_>=self.sessions.iter().filter_map(|(&id,s)|{
   let deadline=s.handshake_started?.checked_add(self.handshake_timeout)?;
   (now>=deadline).then_some(id)
  }).collect();
  for id in &expired{
   self.remove_session(*id);
   self.close_or_defer(*id);
  }
  self.expired_handshakes=self.expired_handshakes.saturating_add(expired.len() as u64);
  expired.len()
 }
 pub fn next_partial_deadline(&self)->Option<Instant>{
  self.sessions.values().filter_map(|s|
   s.partial_started.and_then(|at|at.checked_add(self.partial_timeout))
  ).min()
 }
 pub fn next_partial_delay(&self)->Option<Duration>{
  self.next_partial_deadline().map(|deadline|
   deadline.saturating_duration_since(Instant::now()))
 }
 pub fn expire_partial_frames(&mut self,now:Instant)->usize{
  let expired:Vec<u64>=self.sessions.iter().filter_map(|(&id,s)|{
   let deadline=s.partial_started?.checked_add(self.partial_timeout)?;
   (now>=deadline).then_some(id)
  }).collect();
  for id in &expired{
   self.remove_session(*id);
   self.close_or_defer(*id);
  }
  self.expired_frames=self.expired_frames.saturating_add(expired.len() as u64);
  expired.len()
 }
 pub fn incomplete_bytes(&self)->usize{self.incomplete_bytes}
 pub fn queued_bytes(&self)->usize{self.queued_bytes}
 pub fn stats(&self)->IngressStats{
  IngressStats{
   connections:self.sessions.len(),
   pending_closes:self.close_pending.len(),
   pending_frames:self.sessions.values().map(|s|s.pending.len()).sum(),
   pending_decoded_bytes:self.queued_bytes,
   incomplete_frame_bytes:self.incomplete_bytes,
   max_pending_decoded_bytes:self.max_total_bytes,
   max_incomplete_frame_bytes:self.max_incomplete_bytes,
   expired_partial_frames:self.expired_frames,
   expired_handshakes:self.expired_handshakes,
  }
 }
 fn remove_session(&mut self,id:u64)->Option<Session>{
  let session=self.sessions.remove(&id)?;
  self.queued_bytes-=session.queued_bytes;
  self.incomplete_bytes-=session.incomplete_bytes;
  if let Some(q)=self.shared_quota.as_ref(){
   use std::sync::atomic::Ordering;
   q.sessions.fetch_sub(1,Ordering::AcqRel);
   if session.queued_bytes>0{q.queued_bytes.fetch_sub(session.queued_bytes,Ordering::AcqRel);}
   if session.incomplete_bytes>0{q.incomplete_bytes.fetch_sub(session.incomplete_bytes,Ordering::AcqRel);}
  }
  Some(session)
 }
 pub fn clear_after_shutdown(&mut self){
  let released_sessions=self.sessions.len();
  let released_q=self.queued_bytes;
  let released_inc=self.incomplete_bytes;
  self.sessions.clear();
  self.close_pending.clear();
  self.queued_bytes=0;
  self.incomplete_bytes=0;
  if let Some(q)=self.shared_quota.as_ref(){
   use std::sync::atomic::Ordering;
   if released_sessions>0{q.sessions.fetch_sub(released_sessions,Ordering::AcqRel);}
   if released_q>0{q.queued_bytes.fetch_sub(released_q,Ordering::AcqRel);}
   if released_inc>0{q.incomplete_bytes.fetch_sub(released_inc,Ordering::AcqRel);}
  }
 }
 pub fn connections(&self)->usize{self.sessions.len()}
 pub fn pending_closes(&self)->usize{self.close_pending.len()}
 pub fn needs_retry(&self)->bool{
  if self.handle.is_stopped(){return !self.sessions.is_empty()||!self.close_pending.is_empty();}
  !self.close_pending.is_empty()||self.sessions.values()
   .any(|s|s.closed||!s.credit_outstanding||!s.pending.is_empty())
 }
 fn close_or_defer(&mut self,connection:u64){
  match self.handle.close(connection){
   Ok(())|Err(ReadError::Closed)=>{},
   Err(ReadError::Full)|Err(ReadError::Io(_))|
   Err(ReadError::TooLarge|ReadError::OutboundBudget|ReadError::ConnectionBudget)=>{
    if !self.close_pending.contains(&connection)&&
       self.close_pending.len()>=self.max_sessions{
     // A malicious peer must not manufacture unbounded deferred close
     // state. Fail closed by stopping the entire listener/reactor.
     self.handle.stop();
     self.close_pending.clear();
    }else{
     self.close_pending.insert(connection);
    }
   }
  }
 }
 /// Must be called periodically by a host timer while needs_retry()
 /// is true. Covers downstream mailbox Full and a bounded reactor
 /// command queue temporarily refusing Close/Resume commands.
 pub fn retry_all(&mut self)->Result<usize,Error>{
  // The backend has no command consumer after stop; trying Close or
  // Resume again would only generate errors and infinite retry work.
  if self.handle.is_stopped(){
   self.clear_after_shutdown();
   return Ok(0);
  }
  let now=Instant::now();
  self.expire_partial_frames(now);
  self.expire_handshakes(now);
  let closing:Vec<_>=self.close_pending.iter().copied().collect();
  for id in closing{
   match self.handle.close(id){
    Ok(())|Err(ReadError::Closed)=>{self.close_pending.remove(&id);},
    Err(ReadError::Full)|Err(ReadError::Io(_))|
   Err(ReadError::TooLarge|ReadError::OutboundBudget|ReadError::ConnectionBudget)=>{},
   }
  }
  let retry:Vec<_>=self.sessions.iter()
   .filter(|(_,s)|s.closed||!s.credit_outstanding||!s.pending.is_empty())
   .map(|(id,_)|*id).collect();
  let mut blocked=0;
  let mut first_error=None;
  for id in retry{
   match self.retry(id){
    Ok(Admission::Backpressured)=>blocked+=1,
    Ok(Admission::Armed|Admission::Closed)=>{},
    Err(Error::Reactor(ReadError::Full))=>blocked+=1,
    Err(error)=>{if first_error.is_none(){first_error=Some(error);}},
   }
  }
  if let Some(error)=first_error{return Err(error);}
  Ok(blocked+self.close_pending.len())
 }
 pub fn pending(&self,connection:u64)->Option<usize>{
  self.sessions.get(&connection).map(|s|s.pending.len())
 }
 /// Process one bounded ReadEvent. Never block an Actor scheduler worker.
 /// In the Backpressured state, call retry(connection) after the consumer
 /// makes progress. Do NOT hand out more TCP read credits until then.
 pub fn on_event(&mut self,event:ReadEvent)->Result<Admission,Error>{
  match event{
   ReadEvent::Accepted{connection,..}=>{
    if self.sessions.contains_key(&connection){return Err(Error::DuplicateConnection);}
    if let Some(q)=self.shared_quota.as_ref(){
     use std::sync::atomic::Ordering;
     let mut cur=q.sessions.load(Ordering::Acquire);
     loop{
      if cur>=self.max_sessions{
       self.close_or_defer(connection);
       return Err(Error::Capacity);
      }
      match q.sessions.compare_exchange_weak(cur,cur+1,Ordering::AcqRel,Ordering::Acquire){
       Ok(_)=>break,
       Err(actual)=>cur=actual,
      }
     }
    }else if self.sessions.len()>=self.max_sessions{
     self.close_or_defer(connection);
     return Err(Error::Capacity);
    }
    self.sessions.insert(connection,Session{
     decoder:WireDecoder::new(),pending:VecDeque::new(),
     queued_bytes:0,incomplete_bytes:0,
     partial_started:None,handshake_started:Some(Instant::now()),
     credit_outstanding:false,closed:false,
    });
    self.retry(connection)
   }
   ReadEvent::Data{connection,bytes}=>{
    let (parsed,new_incomplete,old_incomplete)={
     let session=self.sessions.get_mut(&connection).ok_or(Error::UnknownConnection)?;
     if session.closed||!session.credit_outstanding{
      return Err(Error::UnknownConnection);
     }
     session.credit_outstanding=false;
     let parsed=session.decoder.feed_sized(&bytes);
     (parsed,session.decoder.buffered_bytes(),session.incomplete_bytes)
    };
    let frames=match parsed{
     Ok(frames)=>frames,
     Err(error)=>{
      self.close_or_defer(connection);
      self.remove_session(connection);
      return Err(Error::Frame(error));
     }
    };
    if !frames.is_empty(){
     // First complete frame ends the handshake window, even if later
     // messages in the same TCP chunk are held by downstream backpressure.
     self.sessions.get_mut(&connection).expect("session owned")
      .handshake_started=None;
    }
    let next_incomplete=self.incomplete_bytes
     .checked_sub(old_incomplete)
     .and_then(|n|n.checked_add(new_incomplete));
    if next_incomplete.is_none_or(|n|n>self.max_incomplete_bytes){
     self.close_or_defer(connection);
     self.remove_session(connection);
     return Err(Error::Capacity);
    }
    if let Some(q)=self.shared_quota.as_ref(){
     use std::sync::atomic::Ordering;
     if new_incomplete>old_incomplete{
      let delta=new_incomplete-old_incomplete;
      let mut cur=q.incomplete_bytes.load(Ordering::Acquire);
      loop{
       let Some(nxt)=cur.checked_add(delta).filter(|&n|n<=self.max_incomplete_bytes) else{
        self.close_or_defer(connection);
        self.remove_session(connection);
        return Err(Error::Capacity);
       };
       match q.incomplete_bytes.compare_exchange_weak(cur,nxt,Ordering::AcqRel,Ordering::Acquire){
        Ok(_)=>break,
        Err(actual)=>cur=actual,
       }
      }
     }else if old_incomplete>new_incomplete{
      q.incomplete_bytes.fetch_sub(old_incomplete-new_incomplete,Ordering::AcqRel);
     }
    }
    self.incomplete_bytes=next_incomplete.expect("checked");
    let session=self.sessions.get_mut(&connection).expect("session owned");
    session.incomplete_bytes=new_incomplete;
    if session.decoder.is_idle(){
     session.partial_started=None;
    }else if !frames.is_empty()||session.partial_started.is_none(){
     // A completed frame and a new partial frame may share a TCP chunk.
     session.partial_started=Some(Instant::now());
    }
    // WireDecoder guarantees canonical bytes and supplies their
    // original measured lengths. Never allocate/hash a second copy of
    // each payload just for queue accounting.
    let mut sized=Vec::with_capacity(frames.len());
    let mut added=0usize;
    for (frame,bytes) in frames{
     added=added.checked_add(bytes).ok_or(Error::Capacity)?;
     sized.push((frame,bytes));
    }
    let session=self.sessions.get(&connection).ok_or(Error::UnknownConnection)?;
    let over=session.pending.len().checked_add(sized.len())
      .is_none_or(|n|n>self.max_pending)||
     session.queued_bytes.checked_add(added)
      .is_none_or(|n|n>self.max_connection_bytes)||
     self.queued_bytes.checked_add(added)
      .is_none_or(|n|n>self.max_total_bytes);
    if over{
     self.close_or_defer(connection);
     self.remove_session(connection);
     return Err(Error::Capacity);
    }
    if added>0{
     if let Some(q)=self.shared_quota.as_ref(){
      use std::sync::atomic::Ordering;
      let mut cur=q.queued_bytes.load(Ordering::Acquire);
      loop{
       let Some(nxt)=cur.checked_add(added).filter(|&n|n<=self.max_total_bytes) else{
        self.close_or_defer(connection);
        self.remove_session(connection);
        return Err(Error::Capacity);
       };
       match q.queued_bytes.compare_exchange_weak(cur,nxt,Ordering::AcqRel,Ordering::Acquire){
        Ok(_)=>break,
        Err(actual)=>cur=actual,
       }
      }
     }
    }
    let session=self.sessions.get_mut(&connection).ok_or(Error::UnknownConnection)?;
    session.pending.extend(sized);
    session.queued_bytes+=added;
    self.queued_bytes+=added;
    self.retry(connection)
   }
   ReadEvent::Closed{connection,..}=>{
    let Some(session)=self.sessions.get_mut(&connection) else{
     return Err(Error::UnknownConnection);
    };
    session.closed=true;
    session.credit_outstanding=false;
    // A partial final frame is a protocol error, not a complete message.
    if !session.decoder.is_idle(){
     self.remove_session(connection);
     return Err(Error::Frame(wire_frames::Error::InvalidWire(
      cel_wire::Error::Truncated
     )));
    }
    self.retry(connection)
   }
  }
 }
 /// Try flushing each pending canonical envelope to the target Actor.
 /// A saturated target mailbox leaves exact owned messages in FIFO order.
 pub fn retry(&mut self,connection:u64)->Result<Admission,Error>{
  if !self.sessions.contains_key(&connection){return Err(Error::UnknownConnection);}
  loop{
   // Take one owned message with a short session borrow. Neither Actor
   // admission nor a rejected native callback may hold this mutable
   // borrow when a session needs to be closed/replaced.
   let frame=self.sessions.get_mut(&connection)
    .and_then(|session|session.pending.pop_front());
   let Some((frame,bytes))=frame else{break};
   match self.downstream.try_send(connection,frame,bytes){
    Ok(())=>{
     self.sessions.get_mut(&connection).expect("session owned")
      .queued_bytes-=bytes;
     self.queued_bytes-=bytes;
     if bytes>0{
      if let Some(q)=self.shared_quota.as_ref(){
       q.queued_bytes.fetch_sub(bytes,std::sync::atomic::Ordering::AcqRel);
      }
     }
    }
    Err(SendError::Full(frame))=>{
     self.sessions.get_mut(&connection).expect("session owned")
      .pending.push_front((frame,bytes));
     return Ok(Admission::Backpressured);
    }
    Err(SendError::Closed(_)|SendError::RuntimeStopped(_))=>{
     // Release the session and any owned frame bytes BEFORE attempting
     // to submit a reactor Close command.
     self.remove_session(connection);
     self.close_or_defer(connection);
     return Err(Error::DownstreamClosed);
    }
   }
  }
  let session=self.sessions.get(&connection).expect("session owned");
  if session.closed{
   self.remove_session(connection);
   return Ok(Admission::Closed);
  }
  if !session.credit_outstanding{
   // Preserve retryability if the bounded reactor command queue is
   // full: the credit is published only after successful admission.
   self.handle.resume(connection).map_err(Error::Reactor)?;
   self.sessions.get_mut(&connection).expect("session owned")
    .credit_outstanding=true;
  }
  Ok(Admission::Armed)
 }
 /// Explicitly discard a session. The corresponding socket Close command
 /// is bounded/nonblocking and may return Full; callers can retry it.
 pub fn close(&mut self,connection:u64)->Result<(),Error>{
  self.handle.close(connection).map_err(Error::Reactor)?;
  self.remove_session(connection);
  Ok(())
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::collections::BTreeMap;
 use std::net::TcpStream;
 use std::io::Write;
 use std::sync::{Arc,Mutex,mpsc};
 use std::time::Duration;
 use cel_runtime::{ActorDecision,Runtime};
 use cel_schema::Value;
 fn wire(id:u128)->WireEnvelope{
  WireEnvelope{actor_type_id:42,schema_version:1,
   handler_id:7,request_id:id,
   arguments:Value::Record(BTreeMap::from([(1,Value::I64(7))]))}
 }
 #[test]
 fn versioned_actor_receives_old_wire_messages_across_live_migration(){
  use cel_app::{self,GuestError,GuestProgram};
  use cel_code_lifetime::CodeImage;
  use cel_schema::{Schema,Field,Kind,decode};
  use std::sync::mpsc::SyncSender;
  fn program(version:u32,committed:SyncSender<i64>)->Arc<GuestProgram>{
   let mut fields=vec![Field{id:1,name:"counter".into(),
    kind:Kind::I64,default:None}];
   if version>1{
    fields.push(Field{id:2,name:"active".into(),kind:Kind::Bool,
     default:Some(Value::Bool(true))});
   }
   Arc::new(GuestProgram::new(
    Arc::new(CodeImage::new(
     version as u64,[version as u8;32],version,()
    )),
    Schema{type_id:42,version,fields},
    move|_actor,state,message|{
     let Value::Record(args)=message else{return Err(GuestError::Rejected)};
     if args.get(&0)!=Some(&Value::U64(7)){
      return Err(GuestError::Rejected);
     }
     let Some(Value::I64(delta))=args.get(&1) else{
      return Err(GuestError::Rejected);
     };
     let Value::Record(fields)=state else{return Err(GuestError::Rejected)};
     let Some(Value::I64(value))=fields.get_mut(&1) else{
      return Err(GuestError::Rejected);
     };
     *value=value.checked_add(*delta).ok_or(GuestError::Rejected)?;
     committed.send(*value).map_err(|_|GuestError::Rejected)?;
     Ok(Value::I64(*value))
    }
   ).unwrap())
  }
  let runtime=Runtime::new(4,8).unwrap();
  let (committed,results)=mpsc::sync_channel(8);
  let actor=cel_app::spawn(
   &runtime,16,program(1,committed.clone()),
   Value::Record(BTreeMap::from([(1,Value::I64(0))]))
  ).unwrap();
  let registry=Arc::new(WireRegistry::new());
  registry.register(42,7,Schema{type_id:42,version:1,
   fields:vec![Field{id:1,name:"delta".into(),kind:Kind::I64,default:None}]
  }).unwrap();
  registry.register(42,7,Schema{type_id:42,version:2,
   fields:vec![
    Field{id:1,name:"delta".into(),kind:Kind::I64,default:None},
    Field{id:2,name:"notify".into(),kind:Kind::Bool,
     default:Some(Value::Bool(false))}
   ]
  }).unwrap();
  let shared=Arc::new(Mutex::new(None::<WireIngress>));
  let sink=Arc::clone(&shared);
  let network_actor=runtime.spawn(16,move|event:ReadEvent,_|{
   sink.lock().unwrap().as_mut().unwrap().on_event(event).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=crate::read_reactor::TcpReadReactor::bind_credit_controlled(
   "127.0.0.1:0",network_actor,4,4096,16
  ).unwrap();
  *shared.lock().unwrap()=Some(
   WireIngress::new_versioned(server.handle(),actor.clone(),registry,4,32).unwrap()
  );
  let mut client=TcpStream::connect(server.local_addr()).unwrap();
  let old=wire(1);
  client.write_all(&wire_frames::encode(&old).unwrap()).unwrap();
  assert_eq!(results.recv_timeout(Duration::from_secs(2)).unwrap(),7);
  actor.migrate_additive(program(2,committed)).unwrap();
  let next=WireEnvelope{request_id:2,..old};
  client.write_all(&wire_frames::encode(&next).unwrap()).unwrap();
  assert_eq!(results.recv_timeout(Duration::from_secs(2)).unwrap(),14);
  let Value::Record(state)=decode(&actor.snapshot().unwrap()).unwrap() else{
   panic!("expected Actor Record")
  };
  assert_eq!(state.get(&1),Some(&Value::I64(14)));
  assert_eq!(state.get(&2),Some(&Value::Bool(true)));
  server.shutdown();
 }
 #[test]
 fn pending_wire_byte_charge_is_returned_when_actor_accepts(){
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(2);
  let target=runtime.spawn(2,move|message:WireEnvelope,_|{
   tx.send(message).unwrap();ActorDecision::Continue
  }).unwrap();
  let source=runtime.spawn(8,|_event:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut server=crate::read_reactor::TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",source,2,512,4
  ).unwrap();
  let frame=wire(55);
  let bytes=cel_wire::encode(&frame).unwrap().len();
  let mut ingress=WireIngress::new(server.handle(),target,2,2)
   .unwrap().with_memory_limits(bytes,bytes*2).unwrap();
  ingress.sessions.insert(9,Session{
   decoder:WireDecoder::new(),
   pending:VecDeque::from([(frame.clone(),bytes)]),
   queued_bytes:bytes,incomplete_bytes:0,
   partial_started:None,handshake_started:None,
   credit_outstanding:false,closed:true,
  });
  ingress.queued_bytes=bytes;
  assert_eq!(ingress.retry(9).unwrap(),Admission::Closed);
  assert_eq!(ingress.queued_bytes(),0);
  assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),frame);
  server.shutdown();
 }
 #[test]
 fn aggregate_incomplete_frame_budget_rejects_slow_reader_payload(){
  let runtime=Runtime::new(2,8).unwrap();
  let target=runtime.spawn(4,|_frame:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let source=runtime.spawn(4,|_event:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut reactor=crate::read_reactor::TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",source,2,512,4
  ).unwrap();
  let mut ingress=WireIngress::new(reactor.handle(),target,2,4)
   .unwrap().with_incomplete_limit(8).unwrap();
  let id=39;
  let peer="127.0.0.1:2000".parse().unwrap();
  ingress.on_event(ReadEvent::Accepted{connection:id,peer}).unwrap();
  let mut partial=(1024u32).to_le_bytes().to_vec();
  partial.extend_from_slice(&[42u8;40]);
  assert!(matches!(ingress.on_event(ReadEvent::Data{
   connection:id,bytes:partial,
  }),Err(Error::Capacity)));
  assert_eq!(ingress.incomplete_bytes(),0);
  assert_eq!(ingress.connections(),0);
  reactor.shutdown();
 }
 #[test]
 fn wire_byte_limit_rejects_oversized_decoded_pending_message(){
  let runtime=Runtime::new(2,8).unwrap();
  let target=runtime.spawn(4,|_message:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let source=runtime.spawn(4,|_event:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut server=crate::read_reactor::TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",source,2,1024,4
  ).unwrap();
  let mut ingress=WireIngress::new(server.handle(),target,2,4)
   .unwrap().with_memory_limits(8,16).unwrap();
  let id=9;
  let peer="127.0.0.1:1000".parse().unwrap();
  assert!(ingress.on_event(ReadEvent::Accepted{connection:id,peer}).is_ok());
  assert!(matches!(ingress.on_event(ReadEvent::Data{
   connection:id,bytes:wire_frames::encode(&wire(101)).unwrap()
  }),Err(Error::Capacity)));
  assert_eq!(ingress.connections(),0);
  assert_eq!(ingress.queued_bytes(),0);
  server.shutdown();
 }
 #[test]
 fn accepted_but_silent_peer_expires_without_any_partial_frame(){
  let runtime=Runtime::new(2,8).unwrap();
  let target=runtime.spawn(4,|_frame:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let source=runtime.spawn(4,|_event:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut server=crate::read_reactor::TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",source,2,256,4
  ).unwrap();
  let mut ingress=WireIngress::new(server.handle(),target,2,4)
   .unwrap().with_handshake_timeout(Duration::from_secs(5)).unwrap();
  let id=91;
  ingress.on_event(ReadEvent::Accepted{
   connection:id,peer:"127.0.0.1:1000".parse().unwrap()
  }).unwrap();
  let start=ingress.sessions.get(&id).unwrap().handshake_started.unwrap();
  assert_eq!(ingress.expire_handshakes(start+Duration::from_secs(4)),0);
  assert_eq!(ingress.expire_handshakes(start+Duration::from_secs(5)),1);
  assert_eq!(ingress.expired_handshakes(),1);
  assert_eq!(ingress.connections(),0);
  server.shutdown();
 }
 #[test]
 fn slow_partial_frame_expires_at_original_start_despite_trickle(){
  let runtime=Runtime::new(2,8).unwrap();
  let target=runtime.spawn(4,|_wire:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let source=runtime.spawn(4,|_event:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut server=crate::read_reactor::TcpReadReactor::bind_credit_controlled_paused(
   "127.0.0.1:0",source,2,256,4
  ).unwrap();
  let mut ingress=WireIngress::new(server.handle(),target,2,2)
   .unwrap().with_partial_timeout(Duration::from_secs(5)).unwrap();
  let id=72;
  let peer="127.0.0.1:2000".parse().unwrap();
  ingress.on_event(ReadEvent::Accepted{connection:id,peer}).unwrap();
  ingress.on_event(ReadEvent::Data{
   connection:id,bytes:(100u32).to_le_bytes().to_vec()
  }).unwrap();
  let original=ingress.sessions.get(&id).unwrap().partial_started.unwrap();
  ingress.on_event(ReadEvent::Data{connection:id,bytes:vec![1,2]}).unwrap();
  assert_eq!(ingress.sessions.get(&id).unwrap().partial_started,Some(original));
  assert_eq!(ingress.expire_partial_frames(original+Duration::from_secs(4)),0);
  assert_eq!(ingress.expire_partial_frames(original+Duration::from_secs(5)),1);
  assert_eq!(ingress.incomplete_bytes(),0);
  assert_eq!(ingress.expired_frames(),1);
  server.shutdown();
 }
 #[test]
 fn retry_all_is_idle_when_every_connection_has_a_credit(){
  let runtime=Runtime::new(2,8).unwrap();
  let target=runtime.spawn(16,|_frame:WireEnvelope,_|ActorDecision::Continue).unwrap();
  let read_actor=runtime.spawn(16,|_event:ReadEvent,_|ActorDecision::Continue).unwrap();
  let mut server=crate::read_reactor::TcpReadReactor::bind_credit_controlled(
   "127.0.0.1:0",read_actor,4,1024,8
  ).unwrap();
  let mut ingress=WireIngress::new(server.handle(),target,4,32).unwrap();
  assert_eq!(ingress.retry_all().unwrap(),0);
  assert!(!ingress.needs_retry());
  server.shutdown();
 }
 #[test]
 fn framed_actor_messages_cross_real_credit_controlled_tcp(){
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(8);
  let target=runtime.spawn(8,move|env:WireEnvelope,_|{
   tx.send(env).unwrap();ActorDecision::Continue
  }).unwrap();
  let shared=Arc::new(Mutex::new(None::<WireIngress>));
  let sink=Arc::clone(&shared);
  let reader=runtime.spawn(8,move|event:ReadEvent,_|{
   sink.lock().unwrap().as_mut().unwrap().on_event(event).unwrap();
   ActorDecision::Continue
  }).unwrap();
  let mut server=crate::read_reactor::TcpReadReactor::bind_credit_controlled(
   "127.0.0.1:0",reader,4,4096,8
  ).unwrap();
  *shared.lock().unwrap()=Some(WireIngress::new(server.handle(),target,4,32).unwrap());
  let mut client=TcpStream::connect(server.local_addr()).unwrap();
  let first=wire(100);
  let second=wire(200);
  let mut bytes=wire_frames::encode(&first).unwrap();
  bytes.extend_from_slice(&wire_frames::encode(&second).unwrap());
  client.write_all(&bytes).unwrap();
  assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),first);
  assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(),second);
  server.shutdown();
 }
}
