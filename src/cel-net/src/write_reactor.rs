//! Shared Mio TCP write reactor. Many sockets, ONE nonblocking poll thread.
//! Each write uses the generation-safe, CodeImage-pinned OperationTable.
//! Cancellation never releases an in-flight buffer before its owner thread
//! confirms final completion. A partial socket write cannot be rolled back.
use std::collections::{HashMap,HashSet,VecDeque};
use std::io::{self,Write};
use std::net::TcpStream as StdTcpStream;
use std::sync::{Arc,Condvar,Mutex,mpsc::{self,SyncSender,Receiver,TrySendError,TryRecvError}};
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering};
use std::thread::{self,JoinHandle};
use std::time::Duration;
use mio::net::TcpStream;
use mio::{Events,Interest,Poll,Token,Waker};
use cel_io::{OperationTable,OpToken,OpError,IoResult,Completion};
use cel_lifecycle::{ImagePin,RetainReason};
use cel_runtime::ActorRef;

const WAKE:Token=Token(0);
const MAX_EVENT_BATCH:usize=1024;
const MAX_BYTES_PER_TURN:usize=256*1024;
#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct ConnectionId(pub u64);
#[derive(Debug)]
pub enum SubmitError{
 Closed,Full,InvalidCapacity,InvalidPinReason,IdExhausted,Io(io::Error),
 Operation(OpError),
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ReceiptError{Closed}
struct WriteSlot{
 ready:AtomicBool,
 state:Mutex<Option<Option<Completion>>>,
 cv:Condvar,
}
impl WriteSlot{
 fn new()->Arc<Self>{
  Arc::new(Self{
   ready:AtomicBool::new(false),
   state:Mutex::new(None),
   cv:Condvar::new(),
  })
 }
 fn resolve(&self,value:Option<Completion>){
  let mut guard=self.state.lock().unwrap_or_else(|e|e.into_inner());
  if guard.is_none(){
   *guard=Some(value);
   self.ready.store(true,Ordering::Release);
   self.cv.notify_all();
  }
 }
}
struct WriteSlotSender(Arc<WriteSlot>);
impl WriteSlotSender{
 fn send(self,value:Completion){
  self.0.resolve(Some(value));
 }
}
impl Drop for WriteSlotSender{
 fn drop(&mut self){
  if !self.0.ready.load(Ordering::Acquire){
   self.0.resolve(None);
  }
 }
}
pub struct WriteReceipt{
 pub token:OpToken,
 slot:Arc<WriteSlot>,
}
impl WriteReceipt{
 pub fn try_result(&self)->Result<Option<Completion>,ReceiptError>{
  if !self.slot.ready.load(Ordering::Acquire){
   return Ok(None);
  }
  let mut guard=self.slot.state.lock().unwrap_or_else(|e|e.into_inner());
  match guard.take(){
   Some(Some(value))=>Ok(Some(value)),
   Some(None)|None=>Err(ReceiptError::Closed),
  }
 }
 pub fn wait(self,timeout:Duration)->Result<Option<Completion>,ReceiptError>{
  let deadline=std::time::Instant::now()+timeout;
  let mut guard=self.slot.state.lock().unwrap_or_else(|e|e.into_inner());
  loop{
   if let Some(outcome)=guard.take(){
    return match outcome{
     Some(completion)=>Ok(Some(completion)),
     None=>Err(ReceiptError::Closed),
    };
   }
   let now=std::time::Instant::now();
   if now>=deadline{return Ok(None);}
   let (g,wait_res)=self.slot.cv.wait_timeout(guard,deadline.saturating_duration_since(now))
    .unwrap_or_else(|e|e.into_inner());
   guard=g;
   if wait_res.timed_out()&&guard.is_none(){
    return Ok(None);
   }
  }
 }
}
pub struct Registration(Receiver<io::Result<()>>);
impl Registration{
 pub fn wait(self,timeout:Duration)->io::Result<()>{
  self.0.recv_timeout(timeout)
   .map_err(|_|io::Error::new(io::ErrorKind::TimedOut,"registration not completed"))?
 }
}
enum CompletionSink{
 Receipt(WriteSlotSender),
 // Must outlive callback execution, native panic payload and captures.
 Actor{
  callback:Box<dyn FnOnce(Completion)+Send+'static>,
  guard:ImagePin,
 },
}
impl CompletionSink{
 fn deliver(self,result:Completion){
  match self{
   Self::Receipt(sender)=>{sender.send(result);},
   Self::Actor{callback,guard}=>{
    let result=std::panic::catch_unwind(
     std::panic::AssertUnwindSafe(||callback(result))
    );
    // Guest-owned panic payload destructors need the old CodeImage.
    drop(result);
    drop(guard);
   },
  }
 }
}
struct Pending{
 token:OpToken,
 offset:usize,
 sink:CompletionSink,
}
struct Connection{
 stream:TcpStream,
 token:Token,
 queued:VecDeque<Pending>,
 registered:bool,
}
enum Command{
 Register(ConnectionId,StdTcpStream,SyncSender<io::Result<()>>),
 Write(ConnectionId,OpToken,CompletionSink),
 Close(ConnectionId),
}
struct Shared{
 commands:Mutex<Option<SyncSender<Command>>>,
 waker:Arc<Waker>,
 wake_pending:AtomicBool,
 stopped:AtomicBool,
 cancel_epoch:AtomicU64,
 ids:AtomicU64,
 ops:Arc<OperationTable>,
}
impl Shared{
 fn wake(&self)->io::Result<()>{
  if !self.wake_pending.swap(true,Ordering::AcqRel){
   self.waker.wake()?;
  }
  Ok(())
 }
}
#[derive(Clone)]
pub struct WriteHandle{shared:Arc<Shared>}
impl WriteHandle{
 fn admit(&self,command:Command)->Result<(),SubmitError>{
  // Rejected commands may own native callback captures. Release them
  // AFTER leaving the queue-admission mutex, never inside the lock.
  let accepted={
   let guard=self.shared.commands.lock().unwrap_or_else(|p|p.into_inner());
   if self.shared.stopped.load(Ordering::Acquire){
    Err((SubmitError::Closed,command))
   }else{match guard.as_ref(){
    None=>Err((SubmitError::Closed,command)),
    Some(channel)=>match channel.try_send(command){
     Ok(())=>Ok(()),
     Err(TrySendError::Full(command))=>Err((SubmitError::Full,command)),
     Err(TrySendError::Disconnected(command))=>Err((SubmitError::Closed,command)),
    },
   }}
  };
  if let Err((error,command))=accepted{
   drop(command);
   return Err(error);
  }
  // Admission succeeded. A Waker failure is terminal for the reactor,
  // but the command is already queued and MUST NOT be freed again by
  // the submitter (which would double-complete its native OpToken).
  if self.shared.wake().is_err(){
   self.shared.stopped.store(true,Ordering::Release);
  }
  Ok(())
 }
 /// Register an already-connected standard socket from a non-Actor caller.
 /// The operation is asynchronous; wait for Registration outside an Actor.
 pub fn register(&self,stream:StdTcpStream)
 ->Result<(ConnectionId,Registration),SubmitError>{
  let id=self.shared.ids.try_update(Ordering::Relaxed,Ordering::Relaxed,
   |n|n.checked_add(1)).map_err(|_|SubmitError::IdExhausted)?;
  if id==0{return Err(SubmitError::IdExhausted);}
  stream.set_nonblocking(true).map_err(SubmitError::Io)?;
  let (tx,rx)=mpsc::sync_channel(1);
  self.admit(Command::Register(ConnectionId(id),stream,tx))?;
  Ok((ConnectionId(id),Registration(rx)))
 }
 /// Bounded nonblocking submission. The caller supplies a NativeIo pin:
 /// the queued bytes and native image stay live until final completion.
 pub fn send_pinned(
  &self,id:ConnectionId,bytes:Vec<u8>,pin:ImagePin
 )->Result<WriteReceipt,SubmitError>{
  if pin.reason()!=RetainReason::NativeIo{return Err(SubmitError::InvalidPinReason);}
  let token=self.shared.ops.begin_pinned(bytes,pin).map_err(SubmitError::Operation)?;
  let slot=WriteSlot::new();
  if let Err(error)=self.admit(Command::Write(id,token,CompletionSink::Receipt(WriteSlotSender(Arc::clone(&slot))))){
   // No kernel operation has been submitted when queue admission fails.
   let _=self.shared.ops.complete(token,IoResult::Cancelled);
   return Err(error);
  }
  Ok(WriteReceipt{token,slot})
 }
 /// Deliver completion into an Actor mailbox with no thread per request.
 /// Callback-classified CodeImage retention protects a native completion
 /// mapper even after the in-flight NativeIo operation is finalized.
 pub fn send_to_actor<M,F>(
  &self,id:ConnectionId,bytes:Vec<u8>,pin:ImagePin,
  actor:ActorRef<M>,mapper:F
 )->Result<OpToken,SubmitError>
 where M:Send+'static,F:FnOnce(OpToken,Completion)->M+Send+'static{
  if pin.reason()!=RetainReason::NativeIo{
   return Err(SubmitError::InvalidPinReason);
  }
  let callback_pin=pin.reclassify(RetainReason::Callback);
  let token=self.shared.ops.begin_pinned(bytes,pin)
   .map_err(SubmitError::Operation)?;
  let sink=CompletionSink::Actor{
   callback:Box::new(move|completion|{
    let message=mapper(token,completion);
    let _=actor.try_send(message);
   }),
   guard:callback_pin,
  };
  if let Err(error)=self.admit(Command::Write(id,token,sink)){
   let _=self.shared.ops.complete(token,IoResult::Cancelled);
   return Err(error);
  }
  Ok(token)
 }
 /// Cancel is a request, not a promise that no bytes reached the peer.
 /// A partial write reports Bytes(n) plus cancel_requested=true.
 pub fn cancel(&self,token:OpToken)->Result<bool,OpError>{
  let first=self.shared.ops.cancel(token)?;
  if first{
   self.shared.cancel_epoch.fetch_add(1,Ordering::Release);
   let _=self.shared.wake();
  }
  Ok(first)
 }
 pub fn close(&self,id:ConnectionId)->Result<(),SubmitError>{
  self.admit(Command::Close(id))
 }
 pub fn active(&self)->usize{self.shared.ops.active()}
 pub fn stop(&self){
  let mut guard=self.shared.commands.lock().unwrap_or_else(|p|p.into_inner());
  self.shared.stopped.store(true,Ordering::Release);
  guard.take();
  drop(guard);
  let _=self.shared.wake();
 }
}
pub struct TcpWriteReactor{
 handle:WriteHandle,
 worker:Option<JoinHandle<()>>,
}
impl TcpWriteReactor{
 pub fn start(max_connections:usize,max_ops:usize,command_capacity:usize)
 ->io::Result<Self>{
  if max_connections==0||max_ops==0||command_capacity==0{
   return Err(io::Error::new(io::ErrorKind::InvalidInput,"zero reactor limit"));
  }
  let poll=Poll::new()?;
  let waker=Arc::new(Waker::new(poll.registry(),WAKE)?);
  let (tx,rx)=mpsc::sync_channel(command_capacity);
  let shared=Arc::new(Shared{
   commands:Mutex::new(Some(tx)),waker,
   wake_pending:AtomicBool::new(false),
   stopped:AtomicBool::new(false),cancel_epoch:AtomicU64::new(0),
   ids:AtomicU64::new(1),
   ops:Arc::new(OperationTable::new(max_ops)),
  });
  let worker_shared=Arc::clone(&shared);
  let worker=thread::spawn(move||run(poll,rx,worker_shared,max_connections));
  Ok(Self{handle:WriteHandle{shared},worker:Some(worker)})
 }
 pub fn handle(&self)->WriteHandle{self.handle.clone()}
 pub fn shutdown(&mut self){
  self.handle.stop();
  if let Some(worker)=self.worker.take(){let _=worker.join();}
 }
}
impl Drop for TcpWriteReactor{fn drop(&mut self){self.shutdown();}}
fn settle(shared:&Shared,pending:Pending,result:IoResult){
 if let Ok(done)=shared.ops.complete(pending.token,result){
  pending.sink.deliver(done);
 }
}
fn fail_connection(shared:&Shared,mut conn:Connection,code:i32){
 for job in conn.queued.drain(..){
  settle(shared,job,IoResult::Failed(code));
 }
}
fn run(mut poll:Poll,rx:Receiver<Command>,shared:Arc<Shared>,max_conn:usize){
 let mut events=Events::with_capacity(MAX_EVENT_BATCH);
 let mut connections=HashMap::<ConnectionId,Connection>::new();
 let mut token_owner=HashMap::<Token,ConnectionId>::new();
 let mut token_seq=1usize;
 let mut dirty=HashSet::<ConnectionId>::new();
 let mut seen_cancel_epoch=0u64;
 loop{
  shared.wake_pending.store(false,Ordering::Release);
  // Commands are ordered by the mutex-serialized admission channel,
  // including registration before writes submitted from other threads.
  loop{
   match rx.try_recv(){
    Ok(Command::Register(id,stream,reply))=>{
     if connections.len()>=max_conn||token_seq==usize::MAX{
      let _=reply.send(Err(io::Error::other("TCP session limit reached")));
      continue;
     }
     let token=Token(token_seq);token_seq+=1;
     // Keep idle write-only sockets OUT of the pollset. Persistently
     // registering WRITABLE on an idle socket can spin on level-triggered
     // backends; registering READABLE would spin on unread inbound data.
     let stream=TcpStream::from_std(stream);
     connections.insert(id,Connection{
      stream,token,queued:VecDeque::new(),registered:false
     });
     token_owner.insert(token,id);
     let _=reply.send(Ok(()));
    }
    Ok(Command::Write(id,token,sink))=>{
     if let Some(conn)=connections.get_mut(&id){
      conn.queued.push_back(Pending{token,offset:0,sink});
      dirty.insert(id);
     }else{
      settle(&shared,Pending{token,offset:0,sink},IoResult::Failed(-1));
     }
    }
    Ok(Command::Close(id))=>{
     dirty.remove(&id);
     if let Some(mut conn)=connections.remove(&id){
      token_owner.remove(&conn.token);
      if conn.registered{
       let _=poll.registry().deregister(&mut conn.stream);
      }
      fail_connection(&shared,conn,-1);
     }
    }
    Err(TryRecvError::Empty)=>break,
    Err(TryRecvError::Disconnected)=>break,
   }
  }
  // Only touch connections with newly queued writes or a WRITABLE event.
  // A cancellation epoch forces a full scan because cancel() can race
  // without publishing a new queue command. It is NOT the common path.
  let epoch=shared.cancel_epoch.load(Ordering::Acquire);
  if epoch!=seen_cancel_epoch{
   seen_cancel_epoch=epoch;
   dirty.extend(connections.keys().copied());
  }
  if shared.stopped.load(Ordering::Acquire){break;}
  // Nonblocking flush after every external wake, not only on a fresh
  // WRITABLE edge: sockets may remain writable while new writes arrive.
  let mut failed=Vec::new();
  for id in std::mem::take(&mut dirty){
   let Some(conn)=connections.get_mut(&id) else{continue;};
   // No OS buffer is freed until the loop observes cancellation and
   // calls OperationTable::complete() with the final byte count.
   let mut keep=VecDeque::new();
   while let Some(job)=conn.queued.pop_front(){
    if shared.ops.cancelled(job.token).unwrap_or(false){
     let result=if job.offset==0{IoResult::Cancelled}
      else{IoResult::Bytes(job.offset)};
     settle(&shared,job,result);
    }else{keep.push_back(job);}
   }
   conn.queued=keep;
   let mut error=None;
   if !conn.queued.is_empty()&&!conn.registered{
    if let Err(e)=poll.registry().register(
     &mut conn.stream,conn.token,Interest::WRITABLE
    ){
     error=Some(e.raw_os_error().unwrap_or(-1));
    }else{conn.registered=true;}
   }
   let mut bytes_this_turn=0usize;
   let mut budget_yield=false;
   while error.is_none(){
    let Some(job)=conn.queued.front_mut() else{break;};
    if bytes_this_turn>=MAX_BYTES_PER_TURN{
     budget_yield=true;break;
    }
    let token=job.token;
    let offset=job.offset;
    let available=MAX_BYTES_PER_TURN-bytes_this_turn;
    // Exactly one short OpToken snapshot per OS write. The immutable
    // Arc buffer and its CodeImage pin stay live outside the table lock.
    let transfer=shared.ops.with_buffer(token,|bytes|{
     let total=bytes.len();
     if offset>=total{Ok((0usize,total))}
     else{
      let end=offset.saturating_add(available).min(total);
      conn.stream.write(&bytes[offset..end]).map(|n|(n,total))
     }
    });
    match transfer{
     Ok(Ok((n,total)))=>{
      if n==0&&offset<total{error=Some(-1);break;}
      job.offset+=n;
      bytes_this_turn+=n;
      if job.offset>=total{
       let finished=conn.queued.pop_front().expect("front exists");
       settle(&shared,finished,IoResult::Bytes(total));
      }else if bytes_this_turn>=MAX_BYTES_PER_TURN{
       budget_yield=true;break;
      }else{
       // A positive short write is NOT WouldBlock. Continue draining
       // until the socket reports WouldBlock or our fairness budget.
       continue;
      }
     }
     Ok(Err(ref io_error)) if io_error.kind()==io::ErrorKind::WouldBlock=>break,
     Ok(Err(ref io_error)) if io_error.kind()==io::ErrorKind::Interrupted=>continue,
     Ok(Err(io_error))=>{error=Some(io_error.raw_os_error().unwrap_or(-1));break;}
     Err(_)=>{error=Some(-1);break;}
    }
   }
   if budget_yield&&error.is_none(){
    // Explicitly requeue a still-writable connection. Edge-triggered
    // pollers may not deliver a second WRITABLE event after partial writes.
    dirty.insert(id);
    let _=shared.wake();
   }
   if error.is_none()&&conn.queued.is_empty()&&conn.registered{
    // All bytes sent or cancelled; stop requesting continuously-ready
    // writable events until a new command queues more data.
    if let Err(e)=poll.registry().deregister(&mut conn.stream){
     error=Some(e.raw_os_error().unwrap_or(-1));
    }else{conn.registered=false;}
   }
   if let Some(code)=error{failed.push((id,code));}
  }
  for (id,code) in failed{
   if let Some(mut conn)=connections.remove(&id){
    token_owner.remove(&conn.token);
    let _=poll.registry().deregister(&mut conn.stream);
    fail_connection(&shared,conn,code);
   }
  }
  if shared.stopped.load(Ordering::Acquire){break;}
  match poll.poll(&mut events,None){
   Ok(())=>{},
   Err(error) if error.kind()==io::ErrorKind::Interrupted=>continue,
   Err(_)=>break,
  }
  for event in events.iter(){
   if event.token()==WAKE{continue;}
   if let Some(&id)=token_owner.get(&event.token()){
    if event.is_writable(){dirty.insert(id);}
    if event.is_error()||event.is_write_closed(){
     dirty.remove(&id);
     if let Some(mut conn)=connections.remove(&id){
      token_owner.remove(&conn.token);
      let code=conn.stream.take_error().ok().flatten()
       .and_then(|e|e.raw_os_error()).unwrap_or(-1);
      if conn.registered{
       let _=poll.registry().deregister(&mut conn.stream);
      }
      fail_connection(&shared,conn,code);
     }
    }
   }
  }
 }
 for (_,mut conn) in connections.drain(){
  if conn.registered{
   let _=poll.registry().deregister(&mut conn.stream);
  }
  fail_connection(&shared,conn,-1);
 }
 // Seal new admissions BEFORE draining accepted commands. Without
 // this fence, a producer can enqueue a new OpToken after our final
 // try_recv() and leak the native CodeImage pin forever.
 let sender={
  let mut admission=shared.commands.lock().unwrap_or_else(|e|e.into_inner());
  shared.stopped.store(true,Ordering::Release);
  admission.take()
 };
 drop(sender);
 // Every accepted but unprocessed submission must be completed.
 while let Ok(command)=rx.try_recv(){
  match command{
   Command::Write(_,token,sink)=>settle(
    &shared,Pending{token,offset:0,sink},IoResult::Cancelled
   ),
   Command::Register(_,_,reply)=>{
    let _=reply.send(Err(io::Error::other("TCP reactor stopped")));
   },
   Command::Close(_)=>{},
  }
 }
}
#[cfg(test)]
mod tests{
 use super::*;
 use std::io::Read;
 use std::net::TcpListener;
 use cel_code_lifetime::CodeImage;
 use cel_lifecycle::ResidencyRegistry;
 #[test]
 fn native_pinned_write_posts_completion_into_actor_mailbox(){
  use cel_runtime::{Runtime,ActorDecision};
  use std::sync::mpsc;
  let listener=TcpListener::bind("127.0.0.1:0").unwrap();
  let client=StdTcpStream::connect(listener.local_addr().unwrap()).unwrap();
  let (mut server,_)=listener.accept().unwrap();
  server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  let runtime=Runtime::new(2,8).unwrap();
  let (tx,rx)=mpsc::sync_channel(1);
  let actor=runtime.spawn(16,move|result:Completion,_|{
   tx.send(result).unwrap();ActorDecision::Stop
  }).unwrap();
  let mut reactor=TcpWriteReactor::start(4,8,8).unwrap();
  let (id,ready)=reactor.handle().register(client).unwrap();
  ready.wait(Duration::from_secs(2)).unwrap();
  let registry=ResidencyRegistry::new();
  let image=[25u8;32];
  registry.register(Arc::new(CodeImage::new(25,image,1,()))).unwrap();
  reactor.handle().send_to_actor(
   id,b"async".to_vec(),
   registry.pin(image,RetainReason::NativeIo).unwrap(),
   actor,|_token,completion|completion,
  ).unwrap();
  let mut data=[0u8;5];
  server.read_exact(&mut data).unwrap();
  assert_eq!(&data,b"async");
  assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap().result,
   IoResult::Bytes(5));
  reactor.shutdown();
  assert!(registry.reclaim(image));
 }
 #[test]
 fn zero_length_write_releases_native_pin_without_socket_data(){
  let listener=TcpListener::bind("127.0.0.1:0").unwrap();
  let client=StdTcpStream::connect(listener.local_addr().unwrap()).unwrap();
  let (_peer,_)=listener.accept().unwrap();
  let mut reactor=TcpWriteReactor::start(2,2,4).unwrap();
  let (id,ready)=reactor.handle().register(client).unwrap();
  ready.wait(Duration::from_secs(2)).unwrap();
  let registry=ResidencyRegistry::new();
  let image=[17u8;32];
  registry.register(Arc::new(CodeImage::new(17,image,1,()))).unwrap();
  let receipt=reactor.handle().send_pinned(id,Vec::new(),
   registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
  assert_eq!(receipt.wait(Duration::from_secs(2)).unwrap().unwrap().result,
   IoResult::Bytes(0));
  reactor.shutdown();
  assert!(registry.reclaim(image));
 }
 #[test]
 fn large_write_exceeds_turn_budget_but_still_completes(){
  let listener=TcpListener::bind("127.0.0.1:0").unwrap();
  let address=listener.local_addr().unwrap();
  let client=StdTcpStream::connect(address).unwrap();
  let (mut server,_)=listener.accept().unwrap();
  server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
  let mut reactor=TcpWriteReactor::start(4,8,8).unwrap();
  let (id,ready)=reactor.handle().register(client).unwrap();
  ready.wait(Duration::from_secs(2)).unwrap();
  let registry=ResidencyRegistry::new();
  let release=[87u8;32];
  registry.register(Arc::new(CodeImage::new(87,release,1,()))).unwrap();
  let size=MAX_BYTES_PER_TURN+8192;
  let receipt=reactor.handle().send_pinned(id,vec![0x5A;size],
   registry.pin(release,RetainReason::NativeIo).unwrap()).unwrap();
  let mut all=vec![0;size];
  server.read_exact(&mut all).unwrap();
  assert!(all.iter().all(|n|*n==0x5A));
  assert_eq!(receipt.wait(Duration::from_secs(5)).unwrap().unwrap().result,
   IoResult::Bytes(size));
  reactor.shutdown();
  assert!(registry.reclaim(release));
 }
 #[test]
 fn stopped_write_reactor_rejects_fresh_registration(){
  let listener=TcpListener::bind("127.0.0.1:0").unwrap();
  let client=StdTcpStream::connect(listener.local_addr().unwrap()).unwrap();
  let (_peer,_)=listener.accept().unwrap();
  let mut reactor=TcpWriteReactor::start(2,4,4).unwrap();
  let handle=reactor.handle();
  reactor.shutdown();
  assert!(matches!(handle.register(client),Err(SubmitError::Closed)));
  assert_eq!(handle.active(),0);
 }
 #[test]
 fn pinned_nonblocking_socket_write_completes_and_releases_code(){
  let listener=TcpListener::bind("127.0.0.1:0").unwrap();
  let address=listener.local_addr().unwrap();
  let client=StdTcpStream::connect(address).unwrap();
  let (mut accepted,_)=listener.accept().unwrap();
  accepted.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
  let mut reactor=TcpWriteReactor::start(8,32,32).unwrap();
  let (id,registration)=reactor.handle().register(client).unwrap();
  registration.wait(Duration::from_secs(2)).unwrap();
  let registry=ResidencyRegistry::new();
  let image=[6u8;32];
  registry.register(Arc::new(CodeImage::new(6,image,1,()))).unwrap();
  let receipt=reactor.handle().send_pinned(id,b"hello world".to_vec(),
   registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
  let mut output=[0u8;11];
  accepted.read_exact(&mut output).unwrap();
  assert_eq!(&output,b"hello world");
  assert_eq!(receipt.wait(Duration::from_secs(2)).unwrap().unwrap().result,
   IoResult::Bytes(11));
  reactor.shutdown();
  assert!(registry.reclaim(image));
 }

 #[test]
 fn completion_mapper_panic_payload_drops_while_callback_pin_is_live(){
  use std::sync::atomic::{AtomicBool,Ordering};
  struct NativeDrop{
   registry:Arc<ResidencyRegistry>,
   id:[u8;32],
   done:Arc<AtomicBool>,
  }
  impl Drop for NativeDrop{
   fn drop(&mut self){
    assert!(self.registry.pins(self.id).unwrap()>0,
     "panic destructor needs its original CodeImage pin");
    self.done.store(true,Ordering::Release);
   }
  }
  let registry=Arc::new(ResidencyRegistry::new());
  let id=[92u8;32];
  registry.register(Arc::new(CodeImage::new(92,id,1,()))).unwrap();
  let observed=Arc::new(AtomicBool::new(false));
  let owner=Arc::clone(&registry);
  let done=Arc::clone(&observed);
  let sink=CompletionSink::Actor{
   callback:Box::new(move|_|{
    std::panic::panic_any(NativeDrop{registry:owner,id,done});
   }),
   guard:registry.pin(id,RetainReason::Callback).unwrap()
  };
  sink.deliver(Completion{result:IoResult::Bytes(2),cancel_requested:false});
  assert!(observed.load(Ordering::Acquire));
  assert_eq!(registry.pins(id),Ok(0));
  assert!(registry.reclaim(id));
 }
}
