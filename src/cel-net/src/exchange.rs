//! Bounded raw TCP request/EOF-response reactor. Numeric addresses only:
//! DNS never blocks this poll owner. No guest callbacks or native pointers.
use std::collections::{BTreeSet,HashMap,HashSet,VecDeque};
use std::io::{self,Read,Write};
use std::net::{SocketAddr,Shutdown};
use std::sync::Arc;
use std::time::{Duration,Instant};
use mio::{Poll,Events,Interest,Registry,Token,Waker,net::TcpStream};

const WAKE:Token=Token(0);
const TURN_BYTES:usize=64*1024;
const TURN_CALLS:usize=32;
pub const MAX_BYTES:usize=u32::MAX as usize;
enum Phase{Connecting,Writing,Reading}
struct Pending{stream:TcpStream,id:u64,request:Vec<u8>,offset:usize,response:Vec<u8>,
 limit:usize,deadline:Instant,phase:Phase}
pub struct Completion{pub id:u64,pub result:io::Result<Vec<u8>>}
#[derive(Clone)]
pub struct WakeHandle(pub(crate) Arc<Waker>);
impl WakeHandle{pub fn wake(&self)->io::Result<()>{self.0.wake()}}
/// One host thread owns this reactor. Wakers may be shared with producers;
/// sockets and readiness tokens never escape that owner.
pub struct Reactor{
 poll:Poll,events:Events,waker:Arc<Waker>,exchanges:Exchanges,
}

// Exchange tokens are odd, persistent socket tokens are even, and zero wakes
// the owner. Both reactors use the same exchange state machine.
pub(crate) struct Exchanges{
 capacity:Option<usize>,next:usize,
 active:HashMap<Token,Pending>,ids:HashMap<u64,Token>,dirty:VecDeque<Token>,queued:HashSet<Token>,
 deadlines:BTreeSet<(Instant,usize)>,connecting:HashSet<Token>,
}
impl Reactor{
 pub fn new(capacity:usize)->io::Result<Self>{
  let exchanges=Exchanges::new(capacity)?;
  let poll=Poll::new()?;let waker=Arc::new(Waker::new(poll.registry(),WAKE)?);
  Ok(Self{poll,events:Events::with_capacity(256),waker,exchanges})
 }
 pub fn waker(&self)->WakeHandle{WakeHandle(Arc::clone(&self.waker))}
 pub fn submit(&mut self,id:u64,address:SocketAddr,request:Vec<u8>,limit:usize,deadline:Instant)->io::Result<()>{
  self.exchanges.submit(self.poll.registry(),id,address,request,limit,deadline)
 }
 pub fn cancel(&mut self,id:u64)->bool{
  self.exchanges.cancel(self.poll.registry(),id)
 }
 /// Bounded readiness, deadline and dirty-work sweep. Successful TCP writes
 /// mean local socket acceptance, not peer processing or application ACK.
 pub fn poll(&mut self,timeout:Duration)->io::Result<Vec<Completion>>{
  let timeout=self.exchanges.wait_timeout(Instant::now(),timeout);
  match self.poll.poll(&mut self.events,Some(timeout)){
   Ok(())=>{},Err(error) if error.kind()==io::ErrorKind::Interrupted=>self.events.clear(),Err(error)=>return Err(error),
  }
  let mut completed=Vec::new();
  self.exchanges.drive(self.poll.registry(),&self.events,&mut completed);
  Ok(completed)
 }
}

impl Exchanges{
 pub(crate) fn new(capacity:usize)->io::Result<Self>{
  if capacity==0{return Err(io::Error::new(io::ErrorKind::InvalidInput,"TCP exchange capacity must be positive"));}
  Ok(Self{capacity:Some(capacity),next:1,active:HashMap::new(),ids:HashMap::new(),dirty:VecDeque::new(),queued:HashSet::new(),deadlines:BTreeSet::new(),connecting:HashSet::new()})
 }
 pub(crate) fn unbounded()->Self{
  Self{capacity:None,next:1,active:HashMap::new(),ids:HashMap::new(),dirty:VecDeque::new(),queued:HashSet::new(),deadlines:BTreeSet::new(),connecting:HashSet::new()}
 }
 pub(crate) fn submit(&mut self,registry:&Registry,id:u64,address:SocketAddr,request:Vec<u8>,limit:usize,deadline:Instant)->io::Result<()>{
  if self.capacity.is_some_and(|cap|self.active.len()>=cap){return Err(io::Error::new(io::ErrorKind::WouldBlock,"TCP exchange capacity reached"));}
  if limit==0||limit>MAX_BYTES||request.len()>MAX_BYTES||self.ids.contains_key(&id){
   return Err(io::Error::new(io::ErrorKind::InvalidInput,"invalid TCP exchange limits/identity"));
  }
  if Instant::now()>=deadline{return Err(io::Error::new(io::ErrorKind::TimedOut,"TCP exchange deadline elapsed"));}
  let token=Token(self.next);self.next=self.next.checked_add(2).ok_or_else(||io::Error::other("TCP token exhausted"))?;
  let mut stream=TcpStream::connect(address)?;stream.set_nodelay(true)?;
  registry.register(&mut stream,token,Interest::READABLE.add(Interest::WRITABLE))?;
  self.ids.insert(id,token);
  self.deadlines.insert((deadline,token.0));
  self.connecting.insert(token);
  self.active.insert(token,Pending{stream,id,request,offset:0,response:Vec::new(),limit,deadline,phase:Phase::Connecting});
  self.queue(token);
  Ok(())
 }
 fn queue(&mut self,token:Token){if self.active.contains_key(&token)&&self.queued.insert(token){self.dirty.push_back(token);}}
 fn remove(&mut self,registry:&Registry,token:Token)->Option<Pending>{
  let mut pending=self.active.remove(&token)?;self.ids.remove(&pending.id);
  self.deadlines.remove(&(pending.deadline,token.0));
  self.connecting.remove(&token);
  if self.queued.remove(&token){self.dirty.retain(|&queued|queued!=token);}
  let _=registry.deregister(&mut pending.stream);Some(pending)
 }
 pub(crate) fn cancel(&mut self,registry:&Registry,id:u64)->bool{
  let Some(token)=self.ids.get(&id).copied() else{return false;};self.remove(registry,token).is_some()
 }
 pub(crate) fn active_count(&self)->usize{self.active.len()}
 pub(crate) fn wait_timeout(&self,now:Instant,timeout:Duration)->Duration{
  if !self.dirty.is_empty(){return Duration::ZERO;}
  let mut wait=timeout;
  if cfg!(windows)&&!self.connecting.is_empty(){wait=wait.min(Duration::from_millis(2));}
  if let Some(&(at,_))=self.deadlines.first(){wait=wait.min(at.saturating_duration_since(now));}
  wait
 }
 pub(crate) fn drive(&mut self,registry:&Registry,events:&Events,completed:&mut Vec<Completion>){
  if self.active.is_empty(){self.dirty.clear();return;}
  for event in events.iter(){
   let token=event.token();
   if token.0&1!=0{self.queue(token);}
  }
  let now=Instant::now();
  let mut expired=Vec::new();
  while let Some(&(at,raw))=self.deadlines.first(){
   if at<=now{self.deadlines.pop_first();expired.push(Token(raw));}else{break;}
  }
  for token in expired{if let Some(pending)=self.remove(registry,token){completed.push(Completion{id:pending.id,
   result:Err(io::Error::new(io::ErrorKind::TimedOut,"TCP exchange deadline elapsed"))});}}
  #[cfg(windows)]
  for &token in &self.connecting{
   if self.queued.insert(token){self.dirty.push_back(token);}
  }
  // Keep a truncated turn on the dirty queue; edge-triggered readiness may
  // not fire again while bytes remain available in the socket buffer.
  let turns=self.dirty.len().min(128);
  for _ in 0..turns{
   let Some(token)=self.dirty.pop_front() else{break;};self.queued.remove(&token);
   let Some(pending)=self.active.get_mut(&token) else{continue;};
   let was_connecting=matches!(pending.phase,Phase::Connecting);
   let outcome=service(pending,registry,token);
   if was_connecting&&!matches!(pending.phase,Phase::Connecting){self.connecting.remove(&token);}
   match outcome{
    Ok(Progress::Blocked)=>{},Ok(Progress::More)=>self.queue(token),
    outcome=>{
     let result=match outcome{Ok(Progress::Complete)=>Ok(()),Err(error)=>Err(error),_=>unreachable!()};
     let pending=self.remove(registry,token).expect("serviced live socket");
     completed.push(Completion{id:pending.id,result:result.map(|()|pending.response)});
    }
   }
  }
 }
}
enum Progress{Blocked,More,Complete}
fn service(pending:&mut Pending,registry:&mio::Registry,token:Token)->io::Result<Progress>{
 if Instant::now()>=pending.deadline{return Err(io::Error::new(io::ErrorKind::TimedOut,"TCP exchange deadline elapsed"));}
 if matches!(pending.phase,Phase::Connecting){
  if let Some(error)=pending.stream.take_error()?{return Err(error);}
  match pending.stream.peer_addr(){
   Ok(_)=>pending.phase=Phase::Writing,
   Err(error) if matches!(error.kind(),io::ErrorKind::WouldBlock|io::ErrorKind::NotConnected|io::ErrorKind::Interrupted)=>return Ok(Progress::Blocked),
   Err(error)=>return Err(error),
  }
 }
 let mut bytes=0;
 for _ in 0..TURN_CALLS{
  if bytes>=TURN_BYTES{return Ok(Progress::More);}
  if matches!(pending.phase,Phase::Writing){
   if pending.offset==pending.request.len(){
    pending.stream.shutdown(Shutdown::Write)?;pending.request.clear();pending.phase=Phase::Reading;
    registry.reregister(&mut pending.stream,token,Interest::READABLE)?;
    continue;
   }
   let end=pending.request.len().min(pending.offset+TURN_BYTES-bytes);
   match pending.stream.write(&pending.request[pending.offset..end]){
    Ok(0)=>return Err(io::Error::new(io::ErrorKind::WriteZero,"TCP write returned zero")),
    Ok(count)=>{pending.offset+=count;bytes+=count;},
    Err(error) if error.kind()==io::ErrorKind::WouldBlock=>return Ok(Progress::Blocked),
    Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,Err(error)=>return Err(error),
   }
  }else{
   let mut scratch=[0u8;8192];let count=scratch.len().min(pending.limit-pending.response.len()+1).min(TURN_BYTES-bytes);
   match pending.stream.read(&mut scratch[..count]){
    Ok(0)=>return Ok(Progress::Complete),
    Ok(count)=>{
     if count>pending.limit-pending.response.len(){return Err(io::Error::new(io::ErrorKind::InvalidData,"TCP response exceeds max_bytes"));}
     pending.response.extend_from_slice(&scratch[..count]);bytes+=count;
    }
    Err(error) if error.kind()==io::ErrorKind::WouldBlock=>return Ok(Progress::Blocked),
    Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,Err(error)=>return Err(error),
   }
  }
 }
 Ok(Progress::More)
}
