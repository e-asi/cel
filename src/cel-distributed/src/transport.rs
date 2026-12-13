//! Bounded TCP admission and standalone blocking sessions. Actor TCP exclusively
//! hands established sessions to its shared nonblocking data-plane reactor.
//!
//! Run these operations on an administrative thread or an isolated blocking
//! pool, never on an Actor scheduler worker.
//!
//! Two policies exist. `LocalDev` requires both socket endpoints to be
//! loopback and performs no admission: a hello is only an identity claim and
//! the frame checksum stays unkeyed. `Cookie` requires a shared secret and
//! permits non-loopback endpoints: the hello carries an HMAC tag over both
//! identities and fresh nonces, including an initiator confirmation. Business
//! traffic then uses plaintext TCP without per-message authentication.
//!
//! A cookie authorises a peer but never encrypts the stream, so a routable
//! deployment still needs TLS underneath this layer for confidentiality.
//! A successful send only completes local socket writes; it does not confirm
//! remote admission, delivery or execution. No operation retries a message.
use std::fmt;
use std::io;
use std::net::{Shutdown,TcpStream};
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering};
use std::sync::{Arc,Mutex,TryLockError};
use std::time::{Duration,Instant};
use crate::cookie::Cookie;
use crate::node::{NodeIdentity,NodeVisibility};
use crate::{Integrity,Message,decode_with,encode_with};

#[path="transport_support.rs"]
mod support;
#[path="transport_batch.rs"]
mod batch;
#[path="transport_reactor.rs"]
pub(crate) mod reactor;
pub use batch::{BatchFailure,MAX_BATCH_MESSAGES};

/// Frame envelope version, independent of the hello handshake version.
const VERSION:u16=1;
/// Hello handshake version. Bumped whenever admission fields change.
const HELLO_VERSION:u16=3;
const HELLO_MAGIC:&[u8;8]=b"CELPHL03";
const FRAME_MAGIC:&[u8;8]=b"CELPFR01";
/// Fixed hello bytes: the v1 layout plus the 32-byte admission tag.
const HELLO_FIXED:usize=100;
const MAX_HELLO:usize=HELLO_FIXED+255;
const ENVELOPE:usize=44;
const FRAME_PREFIX:usize=4;
pub(crate) const FRAME_OVERHEAD:usize=FRAME_PREFIX+ENVELOPE;
const MAX_FRAME:usize=crate::HEADER+crate::MAX_PAYLOAD;

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub enum TransportPolicy{
 /// No plaintext session is enabled by default.
 #[default]
 Disabled,
 /// Explicit opt-in. Both actual socket endpoints must be loopback and no
 /// admission secret is required.
 LocalDev,
 /// Shared-secret admission. Requires [`PeerOptions::cookie`]; permits
 /// non-loopback endpoints because a peer must prove the secret. Frames are
 /// still plaintext: this authorises peers, it does not hide traffic.
 Cookie,
 /// Production mandatory TLS/mTLS profile (`AUD-20`): rejects raw plaintext TCP
 /// connections and requires a TLS/mTLS layer (e.g. `cel-tls` mTLS) plus cookie.
 TlsRequired,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TransportLimits{
 /// Canonical encoded Message bytes, excluding this transport's envelope.
 pub max_frame_bytes:u32,
 /// Successful incoming frames permitted during this connection lifetime.
 pub max_session_frames:u64,
 /// Incoming wire bytes, including length prefixes and session envelopes.
 pub max_session_bytes:u64,
}
impl Default for TransportLimits{
 fn default()->Self{Self{
  max_frame_bytes:16*1024*1024,max_session_frames:u64::MAX,
  max_session_bytes:u64::MAX,
 }}
}
impl TransportLimits{
 pub(crate) fn validate(&self)->std::result::Result<(),RejectReason>{
  let frame=self.max_frame_bytes as usize;
  if !(crate::HEADER..=MAX_FRAME).contains(&frame)||self.max_session_frames==0||
   self.max_session_bytes<u64::from(self.max_frame_bytes)+(ENVELOPE+FRAME_PREFIX) as u64{
   return Err(RejectReason::Limits);
  }
  Ok(())
 }
 fn intersect(self,other:Self)->Self{Self{
  max_frame_bytes:self.max_frame_bytes.min(other.max_frame_bytes),
  max_session_frames:self.max_session_frames.min(other.max_session_frames),
  max_session_bytes:self.max_session_bytes.min(other.max_session_bytes),
 }}
}
#[derive(Clone,Debug)]
pub struct PeerOptions{
 pub policy:TransportPolicy,
 pub visibility:NodeVisibility,
 pub limits:TransportLimits,
 /// Required when `policy` is [`TransportPolicy::Cookie`]. The secret is
 /// only used during admission; it never encrypts business messages.
 pub cookie:Option<Cookie>,
 /// One absolute deadline covers the complete bidirectional hello.
 pub hello_timeout:Duration,
 /// Each receive gets one deadline for prefix, envelope and Message.
 pub read_timeout:Duration,
 /// Each send gets one deadline for all writes of that Message.
 pub write_timeout:Duration,
 /// When true, non-loopback raw plaintext TCP endpoints are rejected with
 /// [`RejectReason::PlaintextDisallowed`] even under `Cookie` policy (`AUD-20`).
 pub require_tls_for_non_loopback:bool,
}
impl Default for PeerOptions{
 fn default()->Self{Self{
  policy:TransportPolicy::Disabled,visibility:NodeVisibility::Visible,
  limits:TransportLimits::default(),cookie:None,hello_timeout:Duration::from_secs(5),
  read_timeout:Duration::from_secs(30),write_timeout:Duration::from_secs(5),
  require_tls_for_non_loopback:false,
 }}
}
impl PeerOptions{
 /// Production profile requiring TLS/mTLS transport plus shared-secret cookie.
 pub fn production_tls(cookie:Cookie)->Self{
  Self{
   policy:TransportPolicy::TlsRequired,
   cookie:Some(cookie),
   require_tls_for_non_loopback:true,
   ..Self::default()
  }
 }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Operation{Configure,HelloRead,HelloWrite,Send,Receive,Close}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Direction{Send,Receive}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Backpressure{
 DirectionBusy(Direction),
 FrameBytes{size:usize,limit:usize},
 FrameQuota(Direction),ByteQuota(Direction),Allocation,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub enum RejectReason{
 PolicyDisabled,NonLoopback,PlaintextDisallowed,SelfConnection,
 /// The peer did not prove knowledge of the shared cookie.
 Unauthorized,
 /// The configuration selected cookie admission without supplying one.
 MissingCookie,
 InvalidIdentity(String),ExpectedIdentityMismatch,IdentityChanged,
 InvalidTimeout,Limits,Magic,Version,Flags,Role,Visibility,
 MalformedHello,SessionMismatch,FrameLength,
 OutgoingRoute,IncomingRoute,Codec(crate::Error),
 NonceExhausted,
}
#[derive(Debug)]
pub enum TransportError{
 /// The session is unavailable; this never asserts that a remote Actor died.
 Disconnected{operation:Operation,transferred:usize},
 Timeout{operation:Operation,transferred:usize},
 Rejected(RejectReason),
 Backpressure(Backpressure),
 Io{operation:Operation,transferred:usize,source:io::Error},
}
impl fmt::Display for TransportError{
 fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{write!(f,"{self:?}")}
}
impl std::error::Error for TransportError{
 fn source(&self)->Option<&(dyn std::error::Error+'static)>{
  match self{Self::Io{source,..}=>Some(source),_=>None}
 }
}
impl TransportError{
 pub fn transferred(&self)->usize{match self{Self::Disconnected{transferred,..}|Self::Timeout{transferred,..}|Self::Io{transferred,..}=>*transferred,_=>0}}
}
type Result<T>=std::result::Result<T,TransportError>;

/// Directional nonce pairs bind frames to this exact hello exchange. They
/// provide session consistency, not cryptographic replay protection.
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct SessionKey{
 pub local_nonce:u64,pub peer_nonce:u64,
 pub local_incarnation:u64,pub peer_incarnation:u64,
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct SessionInfo{
 pub local:NodeIdentity,pub peer:NodeIdentity,pub key:SessionKey,
 pub visibility:NodeVisibility,
 pub local_limits:TransportLimits,pub peer_limits:TransportLimits,
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct SendReceipt{
 pub session:SessionKey,pub frame_number:u64,
 pub message_bytes:usize,pub wire_bytes:usize,
}
/// Observational counters; simultaneous sends/receives need not appear as
/// one atomic snapshot. Only completely validated frames are counted.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct TransportStats{
 pub sent_frames:u64,pub sent_bytes:u64,pub received_frames:u64,pub received_bytes:u64,
}
struct Channel{stream:TcpStream,frames:u64,bytes:u64}
struct Counters{
 sent_frames:AtomicU64,sent_bytes:AtomicU64,
 received_frames:AtomicU64,received_bytes:AtomicU64,
}
/// Share an `Arc<PeerConnection>` to read and write concurrently. Each direction
/// is serialized with a try-lock: another caller gets Backpressure rather
/// than waiting in an unbounded caller queue. The library owns all socket I/O;
/// callers must not retain TcpStream clones or change its blocking mode.
pub struct PeerConnection{
 info:SessionInfo,options:PeerOptions,send_limits:TransportLimits,
 control:TcpStream,send:Mutex<Channel>,receive:Mutex<Channel>,
 open:Arc<AtomicBool>,counters:Counters,
 credit_stream:AtomicBool,
 actor_stream:AtomicBool,
 reactor:Mutex<Option<reactor::Relay>>,
 authenticated:bool,
}
impl PeerConnection{
 /// Initiator: write our hello, then validate the expected acceptor's hello.
 pub fn connect(stream:TcpStream,local:NodeIdentity,expected_peer:NodeIdentity,options:PeerOptions)->Result<Self>{
  Self::establish(stream,local,expected_peer,options,support::Role::Initiator,None)
 }
 /// Acceptor: validate the expected initiator before returning our own hello.
 /// This takes an already connected socket and never binds or accepts one.
 pub fn accept(stream:TcpStream,local:NodeIdentity,expected_peer:NodeIdentity,options:PeerOptions)->Result<Self>{
  Self::establish(stream,local,expected_peer,options,support::Role::Acceptor,None)
 }
 pub fn connect_before(stream:TcpStream,local:NodeIdentity,peer:NodeIdentity,options:PeerOptions,deadline:Instant)->Result<Self>{Self::establish(stream,local,peer,options,support::Role::Initiator,Some(deadline))}
 pub(crate) fn accept_before(stream:TcpStream,local:NodeIdentity,peer:NodeIdentity,options:PeerOptions,deadline:Instant)->Result<Self>{Self::establish(stream,local,peer,options,support::Role::Acceptor,Some(deadline))}
 fn establish(mut stream:TcpStream,local:NodeIdentity,expected_peer:NodeIdentity,options:PeerOptions,role:support::Role,limit:Option<Instant>)->Result<Self>{
  let result=(||{
   support::validate_endpoints(&stream,&local,&expected_peer,&options)?;
   stream.set_nonblocking(false).map_err(|error|support::io_error(error,Operation::Configure,0))?;
   stream.set_nodelay(true).map_err(|error|support::io_error(error,Operation::Configure,0))?;
   let local_nonce=support::nonce()?;
   let cookie=options.cookie.as_ref();
   let configured=support::deadline(options.hello_timeout)?;let deadline=limit.map_or(configured,|limit|limit.min(configured));
   let hello=|auth:[u8;32]|support::Hello{identity:local.clone(),nonce:local_nonce,role,
    visibility:options.visibility,limits:options.limits,auth};
   let tag=|peer_nonce:u64|match cookie{
    Some(cookie)=>support::hello_tag(cookie,role,&local,local_nonce,&expected_peer,peer_nonce),
    None=>[0u8;32],
   };
   let peer=match role{
    support::Role::Initiator=>{
     // The initiator cannot know the acceptor nonce yet, so it signs zero.
     support::write_hello(&mut stream,&hello(tag(0)),deadline)?;
     let peer=support::read_hello(&mut stream,&local,local_nonce,&expected_peer,role,deadline,cookie)?;
     support::write_confirm(&mut stream,cookie,&local,local_nonce,&peer.identity,peer.nonce,deadline)?;
     peer
    }
    support::Role::Acceptor=>{
     let peer=support::read_hello(&mut stream,&local,local_nonce,&expected_peer,role,deadline,cookie)?;
     // The acceptor signs the initiator nonce it just received, which proves
     // this hello belongs to this connection rather than a recorded one.
     support::write_hello(&mut stream,&hello(tag(peer.nonce)),deadline)?;
     support::read_confirm(&mut stream,cookie,&peer.identity,peer.nonce,&local,local_nonce,deadline)?;
     peer
    }
   };
   let visibility=if options.visibility==NodeVisibility::Hidden||peer.visibility==NodeVisibility::Hidden{
    NodeVisibility::Hidden
   }else{NodeVisibility::Visible};
   let info=SessionInfo{key:SessionKey{
    local_nonce,peer_nonce:peer.nonce,local_incarnation:local.incarnation,
    peer_incarnation:peer.identity.incarnation,
   },local:local.clone(),peer:peer.identity,visibility,
    local_limits:options.limits,peer_limits:peer.limits};
   let send=stream.try_clone().map_err(|error|support::io_error(error,Operation::Configure,0))?;
   let receive=stream.try_clone().map_err(|error|support::io_error(error,Operation::Configure,0))?;
   Ok((info,send,receive,cookie.is_some()))
  })();
  let (info,send,receive,authenticated)=match result{
   Ok(value)=>value,Err(error)=>{let _=stream.shutdown(Shutdown::Both);return Err(error);}
  };
  Ok(Self{
   send_limits:options.limits.intersect(info.peer_limits),info,options,control:stream,authenticated,
   send:Mutex::new(Channel{stream:send,frames:0,bytes:0}),
   receive:Mutex::new(Channel{stream:receive,frames:0,bytes:0}),open:Arc::new(AtomicBool::new(true)),credit_stream:AtomicBool::new(false),actor_stream:AtomicBool::new(false),reactor:Mutex::new(None),
   counters:Counters{sent_frames:AtomicU64::new(0),sent_bytes:AtomicU64::new(0),
    received_frames:AtomicU64::new(0),received_bytes:AtomicU64::new(0)},
  })
 }
 pub fn info(&self)->&SessionInfo{&self.info}
 pub fn read_timeout(&self)->Duration{self.options.read_timeout}
 /// Only the exclusive Actor TCP owner may replace lifetime quotas with its
 /// negotiated, receive-custody-based credit window, before data I/O starts.
 pub(crate) fn enable_credit_stream(&self)->Result<()>{
  if self.stats().sent_frames!=0||self.stats().received_frames!=0{return Err(TransportError::Rejected(RejectReason::SessionMismatch));}
  self.credit_stream.store(true,Ordering::Release);Ok(())
 }
 pub(crate) fn enable_actor_stream(&self)->Result<()>{
  self.enable_credit_stream()?;
  if lock_relay(self).is_some(){return Err(TransportError::Rejected(RejectReason::SessionMismatch));}
  self.actor_stream.store(true,Ordering::Release);Ok(())
 }
 pub fn send_frame_limit(&self)->usize{self.send_limits.max_frame_bytes as usize}
 /// Standalone generic messages retain corruption detection. Native Actor
 /// frames bypass this legacy codec and rely on the established TCP stream.
 fn integrity(&self)->Integrity{
  Integrity::Checksum
 }
 /// True when this session proved a shared cookie. Never implies encryption.
 pub fn is_authenticated(&self)->bool{self.authenticated}
 pub fn is_open(&self)->bool{self.open.load(Ordering::Acquire)}
 pub(crate) fn open_flag(&self)->Arc<AtomicBool>{Arc::clone(&self.open)}
 pub fn stats(&self)->TransportStats{TransportStats{
  sent_frames:self.counters.sent_frames.load(Ordering::Acquire),
  sent_bytes:self.counters.sent_bytes.load(Ordering::Acquire),
  received_frames:self.counters.received_frames.load(Ordering::Acquire),
  received_bytes:self.counters.received_bytes.load(Ordering::Acquire),
 }}
 /// A controller replacing either node incarnation can explicitly fence an
 /// old object. Frames always include the identities captured at hello; this
 /// object has no API that rebinds a socket to another incarnation.
 pub fn verify_identities(&self,local:&NodeIdentity,peer:&NodeIdentity)->Result<()>{
  if local!=&self.info.local||peer!=&self.info.peer{
   return self.fail(TransportError::Rejected(RejectReason::IdentityChanged));
  }
  self.ensure_open(Operation::Configure)
 }
 fn ensure_open(&self,operation:Operation)->Result<()>{
  if self.is_open(){Ok(())}else{Err(TransportError::Disconnected{operation,transferred:0})}
 }
 fn fail<T>(&self,error:TransportError)->Result<T>{
  self.open.store(false,Ordering::Release);let _=self.control.shutdown(Shutdown::Both);Err(error)
 }
 /// Invalid local messages and pre-write quotas leave the session open.
 /// Any actual I/O failure seals both directions, including zero-byte timeouts.
 pub fn send(&self,message:&Message)->Result<SendReceipt>{
  if lock_relay(self).is_some(){
   return self.send_batch(&[message]).map(|mut receipts|receipts.remove(0)).map_err(|failure|failure.error);
  }
  self.ensure_open(Operation::Send)?;
  if message.origin!=self.info.local.id||message.destination.owner!=self.info.peer.id{
   return Err(TransportError::Rejected(RejectReason::OutgoingRoute));
  }
  let size=crate::HEADER.checked_add(message.payload.len())
   .ok_or(TransportError::Backpressure(Backpressure::FrameBytes{size:usize::MAX,limit:self.send_limits.max_frame_bytes as usize}))?;
  if size>self.send_limits.max_frame_bytes as usize{
   return Err(TransportError::Backpressure(Backpressure::FrameBytes{size,limit:self.send_limits.max_frame_bytes as usize}));
  }
  let mut channel=match self.send.try_lock(){
   Ok(channel)=>channel,Err(TryLockError::WouldBlock)=>return Err(TransportError::Backpressure(Backpressure::DirectionBusy(Direction::Send))),
   Err(TryLockError::Poisoned(_))=>return self.fail(TransportError::Disconnected{operation:Operation::Send,transferred:0}),
  };
  self.ensure_open(Operation::Send)?;
  let wire_bytes=FRAME_PREFIX+ENVELOPE+size;
  if lock_relay(self).is_some(){return Err(TransportError::Backpressure(Backpressure::DirectionBusy(Direction::Send)));}
  if !self.credit_stream.load(Ordering::Acquire){support::quota(&channel,self.send_limits,wire_bytes,Direction::Send)?;}
  let encoded=encode_with(message,self.integrity()).map_err(|error|TransportError::Rejected(RejectReason::Codec(error)))?;
  let header=support::frame_header(self.info.key,size)?;
  let deadline=support::deadline(self.options.write_timeout)?;
  let written=support::write_pair(&mut channel.stream,&header,&encoded,deadline);
  if let Err(error)=written{return self.fail(error);}
  channel.frames=channel.frames.saturating_add(1);channel.bytes=channel.bytes.saturating_add(wire_bytes as u64);
  self.counters.sent_frames.store(channel.frames,Ordering::Release);
  self.counters.sent_bytes.store(channel.bytes,Ordering::Release);
  Ok(SendReceipt{session:self.info.key,frame_number:channel.frames,message_bytes:size,wire_bytes})
 }
 pub fn receive(&self)->Result<Message>{
  if lock_relay(self).is_some(){return Err(TransportError::Backpressure(Backpressure::DirectionBusy(Direction::Receive)));}
  self.ensure_open(Operation::Receive)?;
  let mut channel=match self.receive.try_lock(){
   Ok(channel)=>channel,Err(TryLockError::WouldBlock)=>return Err(TransportError::Backpressure(Backpressure::DirectionBusy(Direction::Receive))),
   Err(TryLockError::Poisoned(_))=>return self.fail(TransportError::Disconnected{operation:Operation::Receive,transferred:0}),
  };
  self.ensure_open(Operation::Receive)?;
  let limits=self.info.local_limits;
  if lock_relay(self).is_some(){return Err(TransportError::Backpressure(Backpressure::DirectionBusy(Direction::Receive)));}
  // No bytes are consumed when the whole connection budget is already spent.
  if !self.credit_stream.load(Ordering::Acquire){support::quota(&channel,limits,FRAME_PREFIX+ENVELOPE+crate::HEADER,Direction::Receive)?;}
  let result=(||{
   let deadline=support::deadline(self.options.read_timeout)?;
   let mut prefix=[0u8;FRAME_PREFIX];
   support::read_exact_open(&mut channel.stream,&mut prefix,deadline,Operation::Receive,0,Some(&self.open))?;
   let length=u32::from_le_bytes(prefix) as usize;
   if length<ENVELOPE+crate::HEADER||length>ENVELOPE+limits.max_frame_bytes as usize{
    return Err(TransportError::Rejected(RejectReason::FrameLength));
   }
   let wire_bytes=FRAME_PREFIX+length;
   if !self.credit_stream.load(Ordering::Acquire){support::quota(&channel,limits,wire_bytes,Direction::Receive)?;}
   const RECEIVE_CHUNK:usize=64*1024;
   let mut frame=Vec::new();
   let mut received=0usize;
   while received<length{
    let step=(length-received).min(RECEIVE_CHUNK);
    frame.try_reserve(step).map_err(|_|TransportError::Backpressure(Backpressure::Allocation))?;
    frame.resize(received+step,0);
    support::read_exact_open(
     &mut channel.stream,
     &mut frame[received..received+step],
     deadline,
     Operation::Receive,
     FRAME_PREFIX+received,
     Some(&self.open),
    )?;
    received+=step;
   }
   let bytes=support::frame_payload(&frame,self.info.key)?;
   let message=decode_with(bytes,self.integrity()).map_err(|error|TransportError::Rejected(RejectReason::Codec(error)))?;
   if message.origin!=self.info.peer.id||message.destination.owner!=self.info.local.id{
    return Err(TransportError::Rejected(RejectReason::IncomingRoute));
   }
   Ok((message,wire_bytes))
  })();
  let (message,wire_bytes)=match result{Ok(value)=>value,Err(error)=>return self.fail(error)};
  channel.frames=channel.frames.saturating_add(1);channel.bytes=channel.bytes.saturating_add(wire_bytes as u64);
  self.counters.received_frames.store(channel.frames,Ordering::Release);
  self.counters.received_bytes.store(channel.bytes,Ordering::Release);
  Ok(message)
 }
 /// Shutdown is idempotent and interrupts an outstanding read/write without
 /// acquiring either direction lock. Node lifecycle events belong to the
 /// controller, which must attach its own connection-generation identifier.
 pub fn close(&self)->Result<bool>{
  if !self.open.swap(false,Ordering::AcqRel){return Ok(false);}
  if let Some(relay)=lock_relay(self){relay.wake();}
  match self.control.shutdown(Shutdown::Both){
   Ok(())=>Ok(true),Err(error) if error.kind()==io::ErrorKind::NotConnected=>Ok(true),
   Err(error)=>Err(support::io_error(error,Operation::Close,0)),
  }
 }
}
fn lock_relay(connection:&PeerConnection)->Option<reactor::Relay>{
 connection.reactor.lock().unwrap_or_else(|e|e.into_inner()).clone()
}
impl Drop for PeerConnection{
 fn drop(&mut self){self.open.store(false,Ordering::Release);let _=self.control.shutdown(Shutdown::Both);}
}

#[cfg(test)]
mod tests{
 use super::*;
 use crate::{NodeId,RemoteActor};
 use crate::cookie::Cookie;
 use crate::node::NodeName;
 use std::net::{Ipv4Addr,TcpListener};
 use std::thread;

 const SECRET:&[u8]=b"cel-test-cookie-secret";

 fn identity(name:&str,id:u8,incarnation:u64)->NodeIdentity{
  NodeIdentity::new(NodeName::parse(name).unwrap(),NodeId([id;16]),incarnation).unwrap()
 }
 fn options(policy:TransportPolicy,cookie:Option<Cookie>)->PeerOptions{
  PeerOptions{policy,cookie,..PeerOptions::default()}
 }
 fn message(origin:&NodeIdentity,peer:&NodeIdentity,payload:&[u8])->Message{
  Message{origin:origin.id,
   destination:RemoteActor{slot:7,generation:1,owner:peer.id,owner_epoch:1},
   type_id:1,wire_version:1,request_id:1,flags:0,payload:payload.to_vec()}
 }
 /// Runs one accept on a background thread and returns the bound address.
 fn listening<T,F>(server:F)->(std::net::SocketAddr,thread::JoinHandle<T>)
 where T:Send+'static,F:FnOnce(TcpStream)->T+Send+'static{
  let listener=TcpListener::bind((Ipv4Addr::LOCALHOST,0)).unwrap();
  let address=listener.local_addr().unwrap();
  let handle=thread::spawn(move||{
   let (stream,_)=listener.accept().unwrap();
   server(stream)
  });
  (address,handle)
 }

 #[test]
 fn cookie_session_admits_and_carries_frames(){
  let initiator=identity("a@127.0.0.1",1,1);
  let acceptor=identity("b@127.0.0.1",2,1);
  let cookie=Cookie::new(SECRET).unwrap();
  let server_cookie=cookie.clone();
  let (server_acceptor,server_initiator)=(acceptor.clone(),initiator.clone());
  let (address,handle)=listening(move|stream|{
   let session=PeerConnection::accept(stream,server_acceptor,server_initiator,
    options(TransportPolicy::Cookie,Some(server_cookie)))?;
   let received=session.receive()?;
   Ok::<_,TransportError>((received.payload,session.is_authenticated()))
  });
  let stream=TcpStream::connect(address).unwrap();
  let session=PeerConnection::connect(stream,initiator.clone(),acceptor.clone(),
   options(TransportPolicy::Cookie,Some(cookie))).unwrap();
  assert!(session.is_authenticated());
  session.send(&message(&initiator,&acceptor,b"ping")).unwrap();
  let (payload,authenticated)=handle.join().unwrap().unwrap();
  assert!(authenticated);
  assert_eq!(payload,b"ping");
 }

 #[test]
 fn a_wrong_cookie_never_yields_a_session(){
  let initiator=identity("a@127.0.0.1",1,1);
  let acceptor=identity("b@127.0.0.1",2,1);
  let (server_acceptor,server_initiator)=(acceptor.clone(),initiator.clone());
  let (address,handle)=listening(move|stream|{
   let wrong=Cookie::new(b"a-different-cookie-secret").unwrap();
   PeerConnection::accept(stream,server_acceptor,server_initiator,
    options(TransportPolicy::Cookie,Some(wrong))).map(|_| ())
  });
  let stream=TcpStream::connect(address).unwrap();
  let cookie=Cookie::new(SECRET).unwrap();
  assert!(PeerConnection::connect(stream,initiator,acceptor,
   options(TransportPolicy::Cookie,Some(cookie))).is_err());
  assert!(matches!(handle.join().unwrap(),
   Err(TransportError::Rejected(RejectReason::Unauthorized))));
 }

 #[test]
 fn cookie_policy_without_a_secret_is_refused_before_any_hello(){
  let initiator=identity("a@127.0.0.1",1,1);
  let acceptor=identity("b@127.0.0.1",2,1);
  let (server_acceptor,server_initiator)=(acceptor.clone(),initiator.clone());
  let (address,handle)=listening(move|stream|{
   PeerConnection::accept(stream,server_acceptor,server_initiator,
    options(TransportPolicy::Cookie,None)).map(|_| ())
  });
  let stream=TcpStream::connect(address).unwrap();
  let result=PeerConnection::connect(stream,initiator,acceptor,options(TransportPolicy::Cookie,None));
  assert!(matches!(result,Err(TransportError::Rejected(RejectReason::MissingCookie))));
  assert!(matches!(handle.join().unwrap(),
   Err(TransportError::Rejected(RejectReason::MissingCookie))));
 }

 #[test]
 fn local_dev_sessions_work_but_stay_unauthenticated(){
  let initiator=identity("a@127.0.0.1",1,1);
  let acceptor=identity("b@127.0.0.1",2,1);
  let (server_acceptor,server_initiator)=(acceptor.clone(),initiator.clone());
  let (address,handle)=listening(move|stream|{
   let session=PeerConnection::accept(stream,server_acceptor,server_initiator,
    options(TransportPolicy::LocalDev,None))?;
   let received=session.receive()?;
   Ok::<_,TransportError>((received.payload,session.is_authenticated()))
  });
  let stream=TcpStream::connect(address).unwrap();
  let session=PeerConnection::connect(stream,initiator.clone(),acceptor.clone(),
   options(TransportPolicy::LocalDev,None)).unwrap();
  assert!(!session.is_authenticated());
  session.send(&message(&initiator,&acceptor,b"local")).unwrap();
  let (payload,authenticated)=handle.join().unwrap().unwrap();
  assert!(!authenticated);
  assert_eq!(payload,b"local");
 }

 #[test]
 fn recorded_initiator_hello_requires_fresh_acceptor_confirmation(){
  let a=identity("a@127.0.0.1",1,1);let b=identity("b@127.0.0.1",2,1);
  let cookie=Cookie::new(SECRET).unwrap();let (a2,b2,c2)=(a.clone(),b.clone(),cookie.clone());
  let (address,handle)=listening(move|stream|PeerConnection::accept(stream,b2,a2,options(TransportPolicy::Cookie,Some(c2))));
  let mut stream=TcpStream::connect(address).unwrap();let at=Instant::now()+Duration::from_secs(2);
  let hello=support::Hello{identity:a.clone(),nonce:77,role:support::Role::Initiator,visibility:NodeVisibility::Visible,limits:TransportLimits::default(),auth:support::hello_tag(&cookie,support::Role::Initiator,&a,77,&b,0)};
  support::write_hello(&mut stream,&hello,at).unwrap();
  let peer=support::read_hello(&mut stream,&a,77,&b,support::Role::Initiator,at,Some(&cookie)).unwrap();
  support::write_confirm(&mut stream,Some(&cookie),&a,77,&b,peer.nonce+1,at).unwrap();
  assert!(matches!(handle.join().unwrap(),Err(TransportError::Rejected(RejectReason::Unauthorized))));
 }
 #[test]
 fn hello_tags_bind_role_nonce_and_peer_nonce(){
  let cookie=Cookie::new(SECRET).unwrap();
  let a=identity("a@127.0.0.1",1,1);
  let b=identity("b@127.0.0.1",2,1);
  let base=support::hello_tag(&cookie,support::Role::Initiator,&a,7,&b,0);
  assert_eq!(base,support::hello_tag(&cookie,support::Role::Initiator,&a,7,&b,0));
  assert_ne!(base,support::hello_tag(&cookie,support::Role::Initiator,&a,8,&b,0));
  assert_ne!(base,support::hello_tag(&cookie,support::Role::Acceptor,&a,7,&b,0));
  assert_ne!(base,support::hello_tag(&cookie,support::Role::Initiator,&a,7,&b,9));
 }
 #[test]
 fn production_tls_policy_rejects_raw_plaintext_tcp(){
  let cookie=Cookie::new(SECRET).unwrap();
  let (initiator,acceptor)=(identity("init@127.0.0.1",70,1),identity("accept@127.0.0.1",71,1));
  let (a2,b2,c2)=(initiator.clone(),acceptor.clone(),cookie.clone());
  let (address,handle)=listening(move|stream|
   PeerConnection::accept(stream,b2,a2,PeerOptions::production_tls(c2)).map(|_| ())
  );
  let stream=TcpStream::connect(address).unwrap();
  let err=PeerConnection::connect(stream,initiator,acceptor,PeerOptions::production_tls(cookie)).map(|_| ()).unwrap_err();
  assert!(matches!(err,TransportError::Rejected(RejectReason::PlaintextDisallowed)),"unexpected error: {err:?}");
  let server_err=handle.join().unwrap().unwrap_err();
  assert!(matches!(server_err,TransportError::Rejected(RejectReason::PlaintextDisallowed)),"unexpected server error: {server_err:?}");
 }
}
#[path="transport_receipt.rs"] pub(crate) mod receipt;
