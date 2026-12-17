use std::io::{self,Read,Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering};
use std::time::{Duration,Instant};
use crate::cookie::Cookie;
use crate::node::{NodeIdentity,NodeName,NodeVisibility};
use super::{Backpressure,Channel,Direction,Operation,PeerOptions,RejectReason,Result,
 SessionKey,TransportError,TransportLimits,TransportPolicy,VERSION,HELLO_VERSION,HELLO_MAGIC,
 FRAME_MAGIC,HELLO_FIXED,MAX_HELLO,ENVELOPE,FRAME_PREFIX};

/// Domain separator for hello admission tags.
const HELLO_DOMAIN:&[u8]=b"cel-hello-v3";
const CONFIRM_DOMAIN:&[u8]=b"cel-hello-confirm-v3";

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(super) enum Role{Initiator,Acceptor}
impl Role{
 fn byte(self)->u8{match self{Self::Initiator=>0,Self::Acceptor=>1}}
 fn opposite(self)->Self{match self{Self::Initiator=>Self::Acceptor,Self::Acceptor=>Self::Initiator}}
}
pub(super) struct Hello{
 pub identity:NodeIdentity,pub nonce:u64,pub role:Role,
 pub visibility:NodeVisibility,pub limits:TransportLimits,pub auth:[u8;32],
}
fn rejected<T>(reason:RejectReason)->Result<T>{Err(TransportError::Rejected(reason))}
/// Builds the exact bytes a hello admission tag covers.
///
/// The sender role, its whole identity, its nonce, the expected peer identity
/// and a peer nonce are all bound. The initiator cannot know the acceptor
/// nonce yet, so it always signs a zero placeholder there; the acceptor signs
/// the initiator nonce it actually received. A separate initiator confirmation
/// then proves knowledge of the fresh acceptor challenge before admission.
pub(super) fn hello_message(role:Role,identity:&NodeIdentity,nonce:u64,peer:&NodeIdentity,peer_nonce:u64)->Vec<u8>{
 let peer_name=peer.name.as_str().as_bytes();
 let mut message=Vec::with_capacity(1+16+8+8+16+2+MAX_NODE_NAME+8);
 message.push(role.byte());
 message.extend_from_slice(&identity.id.0);
 message.extend_from_slice(&identity.incarnation.to_le_bytes());
 message.extend_from_slice(&nonce.to_le_bytes());
 message.extend_from_slice(&peer.id.0);
 message.extend_from_slice(&(peer_name.len() as u16).to_le_bytes());
 message.extend_from_slice(peer_name);
 message.extend_from_slice(&peer_nonce.to_le_bytes());
 message.extend_from_slice(&peer.incarnation.to_le_bytes());
 message.extend_from_slice(identity.name.as_str().as_bytes());
 message
}
pub(super) fn hello_tag(cookie:&Cookie,role:Role,identity:&NodeIdentity,nonce:u64,peer:&NodeIdentity,peer_nonce:u64)->[u8;32]{
 cookie.sign(HELLO_DOMAIN,&hello_message(role,identity,nonce,peer,peer_nonce))
}
pub(super) fn write_confirm(stream:&mut TcpStream,cookie:Option<&Cookie>,initiator:&NodeIdentity,nonce:u64,acceptor:&NodeIdentity,peer_nonce:u64,deadline:Instant)->Result<()>{
 let message=hello_message(Role::Initiator,initiator,nonce,acceptor,peer_nonce);
 let tag=cookie.map_or([0;32],|cookie|cookie.sign(CONFIRM_DOMAIN,&message));
 write_all(stream,&tag,deadline,Operation::HelloWrite,0)
}
pub(super) fn read_confirm(stream:&mut TcpStream,cookie:Option<&Cookie>,initiator:&NodeIdentity,nonce:u64,acceptor:&NodeIdentity,peer_nonce:u64,deadline:Instant)->Result<()>{
 let mut tag=[0;32];read_exact(stream,&mut tag,deadline,Operation::HelloRead,0)?;
 let message=hello_message(Role::Initiator,initiator,nonce,acceptor,peer_nonce);
 if cookie.map_or(tag==[0;32],|cookie|cookie.matches(CONFIRM_DOMAIN,&message,&tag)){Ok(())}else{rejected(RejectReason::Unauthorized)}
}
/// The nonce an acceptor signs, and therefore the one a verifier must expect.
pub(super) fn expected_peer_nonce(verifier:Role,local_nonce:u64)->u64{
 match verifier{Role::Acceptor=>0,Role::Initiator=>local_nonce}
}
const MAX_NODE_NAME:usize=crate::node::MAX_NODE_NAME_BYTES;
pub(super) fn deadline(timeout:Duration)->Result<Instant>{
 if timeout.is_zero(){return rejected(RejectReason::InvalidTimeout);}
 Instant::now().checked_add(timeout).ok_or(TransportError::Rejected(RejectReason::InvalidTimeout))
}
pub(super) fn nonce()->Result<u64>{
 // This is uniqueness within a process, not a secret/authentication token.
 // Node incarnation must change whenever a node instance is replaced.
 static NEXT:AtomicU64=AtomicU64::new(1);
 NEXT.try_update(Ordering::Relaxed,Ordering::Relaxed,|value|value.checked_add(1))
  .map_err(|_|TransportError::Rejected(RejectReason::NonceExhausted))
}
pub(super) fn validate_endpoints(stream:&TcpStream,local:&NodeIdentity,expected:&NodeIdentity,options:&PeerOptions)->Result<()>{
 match options.policy{
  TransportPolicy::Disabled=>return rejected(RejectReason::PolicyDisabled),
  TransportPolicy::TlsRequired=>return rejected(RejectReason::PlaintextDisallowed),
  TransportPolicy::Cookie if options.cookie.is_none()=>return rejected(RejectReason::MissingCookie),
  TransportPolicy::LocalDev|TransportPolicy::Cookie=>{}
 }
 local.validate().map_err(|error|TransportError::Rejected(RejectReason::InvalidIdentity(format!("{error:?}"))))?;
 expected.validate().map_err(|error|TransportError::Rejected(RejectReason::InvalidIdentity(format!("{error:?}"))))?;
 if local.id==expected.id||local.name==expected.name{return rejected(RejectReason::SelfConnection);}
 options.limits.validate().map_err(TransportError::Rejected)?;
 for timeout in [options.hello_timeout,options.read_timeout,options.write_timeout]{deadline(timeout)?;}
 let local_addr=stream.local_addr().map_err(|error|io_error(error,Operation::Configure,0))?;
 let peer_addr=stream.peer_addr().map_err(|error|io_error(error,Operation::Configure,0))?;
 // Cookie sessions may leave loopback because the peer proves the secret;
 // LocalDev stays same-host because it has no admission at all.
 let loopback=local_addr.ip().is_loopback()&&peer_addr.ip().is_loopback();
 if !loopback&&options.policy!=TransportPolicy::Cookie{return rejected(RejectReason::NonLoopback);}
 if !loopback&&options.require_tls_for_non_loopback{return rejected(RejectReason::PlaintextDisallowed);}
 if local_addr==peer_addr{return rejected(RejectReason::SelfConnection);}
 Ok(())
}
pub(super) fn io_error(error:io::Error,operation:Operation,transferred:usize)->TransportError{
 match error.kind(){
  io::ErrorKind::TimedOut|io::ErrorKind::WouldBlock=>TransportError::Timeout{operation,transferred},
  io::ErrorKind::UnexpectedEof|io::ErrorKind::WriteZero|io::ErrorKind::BrokenPipe|
  io::ErrorKind::ConnectionAborted|io::ErrorKind::ConnectionReset|io::ErrorKind::NotConnected=>
   TransportError::Disconnected{operation,transferred},
  _=>TransportError::Io{operation,transferred,source:error},
 }
}
fn remaining(deadline:Instant,operation:Operation,transferred:usize)->Result<Duration>{
 let duration=deadline.checked_duration_since(Instant::now())
  .filter(|duration|!duration.is_zero())
  .ok_or(TransportError::Timeout{operation,transferred})?;
 // Kernel timeout resolution is coarser than Instant. Progress never resets
 // the absolute deadline, including a peer sending one byte at a time.
 Ok(duration.max(Duration::from_millis(1)))
}
pub(super) fn read_exact(stream:&mut TcpStream,bytes:&mut [u8],deadline:Instant,operation:Operation,base:usize)->Result<()>{
 read_exact_open(stream,bytes,deadline,operation,base,None)
}
/// A duplicated Windows socket need not interrupt an outstanding timed
/// recv immediately on shutdown. Short waits bound cancellation latency;
/// partial progress and the original whole-frame deadline stay intact.
pub(super) fn read_exact_open(stream:&mut TcpStream,bytes:&mut [u8],deadline:Instant,operation:Operation,base:usize,open:Option<&AtomicBool>)->Result<()>{
 let mut done=0;
 while done<bytes.len(){
  let progress=base+done;
  if open.is_some_and(|open|!open.load(Ordering::Acquire)){return Err(TransportError::Disconnected{operation,transferred:progress});}
  let left=remaining(deadline,operation,progress)?;let wait=if open.is_some(){left.min(Duration::from_millis(100))}else{left};
  stream.set_read_timeout(Some(wait))
   .map_err(|error|io_error(error,operation,progress))?;
  match stream.read(&mut bytes[done..]){
   Ok(0)=>return Err(TransportError::Disconnected{operation,transferred:progress}),
   Ok(count)=>done+=count,
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(error) if open.is_some()&&matches!(error.kind(),io::ErrorKind::TimedOut|io::ErrorKind::WouldBlock)=>continue,
   Err(error)=>return Err(io_error(error,operation,progress)),
  }
 }
 Ok(())
}
pub(super) fn write_all(stream:&mut TcpStream,bytes:&[u8],deadline:Instant,operation:Operation,base:usize)->Result<()>{
 let mut done=0;
 while done<bytes.len(){
  let progress=base+done;
  stream.set_write_timeout(Some(remaining(deadline,operation,progress)?))
   .map_err(|error|io_error(error,operation,progress))?;
  match stream.write(&bytes[done..]){
   Ok(0)=>return Err(TransportError::Disconnected{operation,transferred:progress}),
   Ok(count)=>done+=count,
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(error)=>return Err(io_error(error,operation,progress)),
  }
 }
 Ok(())
}
/// Gather a complete transport frame without concatenating header/body.
/// Short writes advance across both buffers under the same absolute deadline;
/// callers seal the session on any I/O failure, including partial progress.
pub(super) fn write_pair(stream:&mut TcpStream,mut first:&[u8],mut second:&[u8],deadline:Instant)->Result<()>{
 let mut done=0;
 while !first.is_empty()||!second.is_empty(){
  stream.set_write_timeout(Some(remaining(deadline,Operation::Send,done)?))
   .map_err(|error|io_error(error,Operation::Send,done))?;
  let buffers=[io::IoSlice::new(first),io::IoSlice::new(second)];
  match stream.write_vectored(&buffers){
   Ok(0)=>return Err(TransportError::Disconnected{operation:Operation::Send,transferred:done}),
   Ok(count)=>{
    done+=count;
    if count<=first.len(){first=&first[count..];}
    else{let after=count-first.len();first=&[];second=&second[after..];}
   },
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(error)=>return Err(io_error(error,Operation::Send,done)),
  }
 }
 Ok(())
}
pub(super) fn write_slices(stream:&mut TcpStream,buffers:&[&[u8]],deadline:Instant)->Result<usize>{
 gather_write(stream,buffers,|stream,done|stream.set_write_timeout(Some(remaining(deadline,Operation::Send,done)?)).map_err(|error|io_error(error,Operation::Send,done)))
}
fn gather_write<W:Write>(writer:&mut W,buffers:&[&[u8]],mut before:impl FnMut(&mut W,usize)->Result<()>)->Result<usize>{
 let(mut index,mut offset,mut done)=(0,0,0);
 while index<buffers.len(){
  if offset==buffers[index].len(){index+=1;offset=0;continue;}
  before(writer,done)?;
  let mut slices=[io::IoSlice::new(&[]);64];
  slices[0]=io::IoSlice::new(&buffers[index][offset..]);
  let mut slice_count=1usize;
  for bytes in &buffers[index+1..]{
   if slice_count==slices.len(){break;}
   slices[slice_count]=io::IoSlice::new(bytes);
   slice_count+=1;
  }
  let count=match writer.write_vectored(&slices[..slice_count]){
   Ok(0)=>return Err(TransportError::Disconnected{operation:Operation::Send,transferred:done}),
   Ok(count)=>count,Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(error)=>return Err(io_error(error,Operation::Send,done)),
  };
  done+=count;let mut advance=count;
  while index<buffers.len(){
   let left=buffers[index].len()-offset;
   if advance<left{offset+=advance;break;}
   advance-=left;index+=1;offset=0;
  }
 }
 Ok(done)
}
#[cfg(test)]
mod gather_tests{
 use super::*;
 struct Short{out:Vec<u8>,chunk:usize,fail_at:Option<usize>,interrupt:bool}
 impl Write for Short{
  fn flush(&mut self)->io::Result<()>{Ok(())}
  fn write(&mut self,bytes:&[u8])->io::Result<usize>{self.write_vectored(&[io::IoSlice::new(bytes)])}
  fn write_vectored(&mut self,slices:&[io::IoSlice<'_>])->io::Result<usize>{
   if self.interrupt{self.interrupt=false;return Err(io::ErrorKind::Interrupted.into());}
   if self.fail_at==Some(self.out.len()){return Err(io::ErrorKind::BrokenPipe.into());}
   let limit=self.chunk.min(self.fail_at.map_or(usize::MAX,|n|n-self.out.len()));let mut count=0;
   for slice in slices{let part=(limit-count).min(slice.len());self.out.extend_from_slice(&slice[..part]);count+=part;if count==limit{break;}}
   Ok(count)
  }
 }
 #[test]fn short_writes_cross_all_frame_boundaries(){
  for chunk in 1..20{let mut writer=Short{out:vec![],chunk,fail_at:None,interrupt:true};assert_eq!(gather_write(&mut writer,&[b"ab",b"",b"cdef",b"ghi"],|_,_|Ok(())).unwrap(),9);assert_eq!(writer.out,b"abcdefghi");}
 }
 #[test]fn failures_keep_exact_prefix_and_deadline_progress(){
  for at in 0..9{let mut writer=Short{out:vec![],chunk:3,fail_at:Some(at),interrupt:false};let error=gather_write(&mut writer,&[b"ab",b"cdef",b"ghi"],|_,_|Ok(())).unwrap_err();assert_eq!(error.transferred(),at);assert_eq!(writer.out,&b"abcdefghi"[..at]);}
  let mut writer=Short{out:vec![],chunk:2,fail_at:None,interrupt:false};
  let error=gather_write(&mut writer,&[b"abcdef"],|_,done|if done>=2{Err(TransportError::Timeout{operation:Operation::Send,transferred:done})}else{Ok(())}).unwrap_err();assert_eq!(error.transferred(),2);
 }
}
#[cfg(test)]
mod cancellation_tests{
 use super::*;
 #[test]
 fn partial_read_survives_cancellation_poll_timeouts(){
  let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
  let writer=std::thread::spawn(move||{
   let mut stream=TcpStream::connect(address).unwrap();stream.write_all(b"ab").unwrap();
   std::thread::sleep(Duration::from_millis(150));stream.write_all(b"cd").unwrap();
  });
  let(mut stream,_)=listener.accept().unwrap();let mut bytes=[0;4];let open=AtomicBool::new(true);
  read_exact_open(&mut stream,&mut bytes,Instant::now()+Duration::from_secs(1),Operation::Receive,0,Some(&open)).unwrap();
  assert_eq!(&bytes,b"abcd");writer.join().unwrap();
 }
}
pub(super) fn quota(channel:&Channel,limits:TransportLimits,wire_bytes:usize,direction:Direction)->Result<()>{
 if channel.frames.checked_add(1).is_none_or(|frames|frames>limits.max_session_frames){
  return Err(TransportError::Backpressure(Backpressure::FrameQuota(direction)));
 }
 if channel.bytes.checked_add(wire_bytes as u64).is_none_or(|bytes|bytes>limits.max_session_bytes){
  return Err(TransportError::Backpressure(Backpressure::ByteQuota(direction)));
 }
 Ok(())
}
pub(super) fn write_hello(stream:&mut TcpStream,hello:&Hello,deadline:Instant)->Result<()>{
 let name=hello.identity.name.as_str().as_bytes();
 if name.len()>255{return rejected(RejectReason::MalformedHello);}
 let mut bytes=Vec::with_capacity(FRAME_PREFIX+HELLO_FIXED+name.len());
 bytes.extend_from_slice(&((HELLO_FIXED+name.len()) as u32).to_le_bytes());
 bytes.extend_from_slice(HELLO_MAGIC);bytes.extend_from_slice(&HELLO_VERSION.to_le_bytes());
 bytes.extend_from_slice(&0u16.to_le_bytes());bytes.push(hello.role.byte());
 bytes.push(match hello.visibility{NodeVisibility::Visible=>0,NodeVisibility::Hidden=>1});
 bytes.extend_from_slice(&hello.identity.id.0);
 bytes.extend_from_slice(&hello.identity.incarnation.to_le_bytes());
 bytes.extend_from_slice(&hello.nonce.to_le_bytes());
 bytes.extend_from_slice(&hello.limits.max_frame_bytes.to_le_bytes());
 bytes.extend_from_slice(&hello.limits.max_session_frames.to_le_bytes());
 bytes.extend_from_slice(&hello.limits.max_session_bytes.to_le_bytes());
 bytes.extend_from_slice(&hello.auth);
 bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());bytes.extend_from_slice(name);
 write_all(stream,&bytes,deadline,Operation::HelloWrite,0)
}
struct Cursor<'a>{bytes:&'a [u8],position:usize}
impl<'a> Cursor<'a>{
 fn take(&mut self,length:usize)->Result<&'a [u8]>{
  let end=self.position.checked_add(length).ok_or(TransportError::Rejected(RejectReason::MalformedHello))?;
  let value=self.bytes.get(self.position..end).ok_or(TransportError::Rejected(RejectReason::MalformedHello))?;
  self.position=end;Ok(value)
 }
 fn array<const N:usize>(&mut self)->Result<[u8;N]>{
  self.take(N)?.try_into().map_err(|_|TransportError::Rejected(RejectReason::MalformedHello))
 }
 fn byte(&mut self)->Result<u8>{Ok(self.array::<1>()?[0])}
 fn u16(&mut self)->Result<u16>{Ok(u16::from_le_bytes(self.array()?))}
 fn u32(&mut self)->Result<u32>{Ok(u32::from_le_bytes(self.array()?))}
 fn u64(&mut self)->Result<u64>{Ok(u64::from_le_bytes(self.array()?))}
}
pub(super) fn read_hello(stream:&mut TcpStream,local:&NodeIdentity,local_nonce:u64,expected:&NodeIdentity,role:Role,deadline:Instant,cookie:Option<&Cookie>)->Result<Hello>{
 let mut prefix=[0;FRAME_PREFIX];read_exact(stream,&mut prefix,deadline,Operation::HelloRead,0)?;
 let length=u32::from_le_bytes(prefix) as usize;
 if !(HELLO_FIXED..=MAX_HELLO).contains(&length){return rejected(RejectReason::MalformedHello);}
 let mut bytes=vec![0;length];read_exact(stream,&mut bytes,deadline,Operation::HelloRead,FRAME_PREFIX)?;
 let mut cursor=Cursor{bytes:&bytes,position:0};
 if cursor.take(8)?!=HELLO_MAGIC{return rejected(RejectReason::Magic);}
 if cursor.u16()?!=HELLO_VERSION{return rejected(RejectReason::Version);}
 if cursor.u16()?!=0{return rejected(RejectReason::Flags);}
 if cursor.byte()?!=role.opposite().byte(){return rejected(RejectReason::Role);}
 let visibility=match cursor.byte()?{0=>NodeVisibility::Visible,1=>NodeVisibility::Hidden,_=>return rejected(RejectReason::Visibility)};
 let id=crate::NodeId(cursor.array()?);let incarnation=cursor.u64()?;let nonce=cursor.u64()?;
 if nonce==0{return rejected(RejectReason::SessionMismatch);}
 let limits=TransportLimits{max_frame_bytes:cursor.u32()?,max_session_frames:cursor.u64()?,max_session_bytes:cursor.u64()?};
 limits.validate().map_err(TransportError::Rejected)?;
 let auth=cursor.array()?;
 let name_length=usize::from(cursor.u16()?);
 let name=std::str::from_utf8(cursor.take(name_length)?)
  .map_err(|_|TransportError::Rejected(RejectReason::MalformedHello))?;
 let name=NodeName::parse(name).map_err(|_|TransportError::Rejected(RejectReason::MalformedHello))?;
 if cursor.position!=bytes.len(){return rejected(RejectReason::MalformedHello);}
 let identity=NodeIdentity::new(name,id,incarnation)
  .map_err(|error|TransportError::Rejected(RejectReason::InvalidIdentity(format!("{error:?}"))))?;
 if identity.id==local.id||identity.name==local.name{return rejected(RejectReason::SelfConnection);}
 if &identity!=expected{return rejected(RejectReason::ExpectedIdentityMismatch);}
 if let Some(cookie)=cookie{
  let peer_nonce=expected_peer_nonce(role,local_nonce);
  let message=hello_message(role.opposite(),&identity,nonce,local,peer_nonce);
  if !cookie.matches(HELLO_DOMAIN,&message,&auth){return rejected(RejectReason::Unauthorized);}
 }
 Ok(Hello{identity,nonce,role:role.opposite(),visibility,limits,auth})
}
pub(super) fn frame_header(key:SessionKey,message_bytes:usize)->Result<[u8;FRAME_PREFIX+ENVELOPE]>{
 frame_header_profile(key,message_bytes,false)
}
pub(super) fn frame_header_profile(key:SessionKey,message_bytes:usize,actor:bool)->Result<[u8;FRAME_PREFIX+ENVELOPE]>{
 let length=message_bytes.checked_add(ENVELOPE).and_then(|n|u32::try_from(n).ok()).ok_or(TransportError::Rejected(RejectReason::FrameLength))?;
 let mut bytes=[0;FRAME_PREFIX+ENVELOPE];
 bytes[..4].copy_from_slice(&length.to_le_bytes());bytes[4..12].copy_from_slice(FRAME_MAGIC);
 bytes[12..14].copy_from_slice(&VERSION.to_le_bytes());bytes[14..16].copy_from_slice(&u16::from(actor).to_le_bytes());
 for (slot,value) in bytes[16..].as_chunks_mut::<8>().0.iter_mut().zip([key.local_nonce,key.peer_nonce,key.local_incarnation,key.peer_incarnation]){slot.copy_from_slice(&value.to_le_bytes());}
 Ok(bytes)
}
pub(super) fn frame_payload(bytes:&[u8],key:SessionKey)->Result<&[u8]>{
 frame_payload_profile(bytes,key,false)
}
pub(super) fn frame_payload_profile(bytes:&[u8],key:SessionKey,actor:bool)->Result<&[u8]>{
 let mut cursor=Cursor{bytes,position:0};
 if cursor.take(8)?!=FRAME_MAGIC{return rejected(RejectReason::Magic);}
 if cursor.u16()?!=VERSION{return rejected(RejectReason::Version);}
 if cursor.u16()?!=u16::from(actor){return rejected(RejectReason::Flags);}
 let values=[cursor.u64()?,cursor.u64()?,cursor.u64()?,cursor.u64()?];
 if values!=[key.peer_nonce,key.local_nonce,key.peer_incarnation,key.local_incarnation]{return rejected(RejectReason::SessionMismatch);}
 Ok(&bytes[cursor.position..])
}
