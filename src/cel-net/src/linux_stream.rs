//! Bounded Linux native-epoll TCP write queue.
//!
//! epoll is readiness, not kernel-owned completion. The Host drains a
//! short nonblocking syscall budget and only then rearms EPOLLONESHOT.
//! Guest-native buffers are always paired with their original image pin.
#![cfg(target_os="linux")]

use std::collections::{HashMap,VecDeque};
use std::io;
use std::sync::{Mutex,MutexGuard};
use cel_lifecycle::{ImagePin,RetainReason};
use crate::linux_epoll::{
    EpollError,EpollInterest,EpollReady,EpollReactor,EpollSocketLease,EpollToken
};
use cel_lifecycle::PinnedResource;

fn lock<T>(mutex:&Mutex<T>)->MutexGuard<'_,T>{
    mutex.lock().unwrap_or_else(|poison|poison.into_inner())
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum QueueReject{
    Closed,Empty,TooLarge,Full,ConnectionFull,InvalidNativePin,
}
/// Errors always return ownership of the original submission; never
/// run native Drop glue while the write-queue mutex is held.
pub struct RejectedWrite{
    pub reason:QueueReject,
    pub bytes:Vec<u8>,
    pub pin:Option<ImagePin>,
}
impl std::fmt::Debug for RejectedWrite{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.debug_struct("RejectedWrite")
            .field("reason",&self.reason)
            .field("bytes",&self.bytes.len())
            .field("native_pin",&self.pin.is_some())
            .finish()
    }
}
struct Pending{
    bytes:Vec<u8>,
    offset:usize,
    pin:Option<ImagePin>,
}
impl Pending{
    fn remaining(&self)->usize{self.bytes.len()-self.offset}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct FlushReport{
    pub written:usize,
    pub completed:usize,
    pub blocked:bool,
    pub remaining:usize,
}
impl FlushReport{
    pub fn interest(&self)->EpollInterest{
        if self.remaining!=0{EpollInterest::READ_WRITE}
        else{EpollInterest::READ}
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct QueueStats{
    pub connections:usize,
    pub pending_bytes:usize,
    pub pending_messages:usize,
    pub closed:bool,
}
#[derive(Default)]
struct ConnectionQueue{
    items:VecDeque<Pending>,
    remaining:usize,
}
struct QueueState{
    pending:HashMap<EpollToken,ConnectionQueue>,
    flushing:HashMap<EpollToken,(usize,usize)>,
    cancelled_while_flushing:std::collections::HashSet<EpollToken>,
    total:usize,
    messages:usize,
    closed:bool,
    eof_tokens:std::collections::HashSet<EpollToken>,
}
/// All accepted queue submissions are owned by this Host queue until
/// their short nonblocking write finishes or Host explicitly cancels.
pub struct EpollWriteQueue{
    state:Mutex<QueueState>,
    global_budget:usize,
    per_connection_budget:usize,
    max_message:usize,
    turn_budget:usize,
}
impl EpollWriteQueue{
    pub fn new(
        global_budget:usize,per_connection_budget:usize,
        max_message:usize,turn_budget:usize
    )->io::Result<Self>{
        if global_budget==0||per_connection_budget==0||
           max_message==0||turn_budget==0||
           max_message>per_connection_budget||
           per_connection_budget>global_budget{
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                                      "invalid native TCP queue limits"));
        }
        Ok(Self{
            state:Mutex::new(QueueState{
                pending:HashMap::new(),
                flushing:HashMap::new(),
                cancelled_while_flushing:std::collections::HashSet::new(),
                total:0,
                messages:0,closed:false,
                eof_tokens:std::collections::HashSet::new(),
            }),
            global_budget,per_connection_budget,max_message,turn_budget,
        })
    }
    pub fn enqueue(
        &self,token:EpollToken,bytes:Vec<u8>,pin:Option<ImagePin>
    )->Result<(),RejectedWrite>{
        let size=bytes.len();
        let reason=if pin.as_ref().is_some_and(|p|
            p.reason()!=RetainReason::NativeIo
        ){Some(QueueReject::InvalidNativePin)}
        else if size==0{Some(QueueReject::Empty)}
        else if size>self.max_message{Some(QueueReject::TooLarge)}
        else{None};
        if let Some(reason)=reason{
            return Err(RejectedWrite{reason,bytes,pin});
        }
        // Bytes and ImagePin remain owned outside the mutex on every
        // rejection path; accepted values move into the bounded queue.
        let mut entry=Some(Pending{bytes,offset:0,pin});
        let result={
            let mut state=lock(&self.state);
            if state.closed{Err(QueueReject::Closed)}
            else if state.total.checked_add(size)
                .filter(|n|*n<=self.global_budget).is_none(){
                Err(QueueReject::Full)
            }else{
                let connection_used=state.pending.get(&token)
                    .map(|queue|queue.remaining)
                    .unwrap_or(0)
                    + state.flushing.get(&token).map_or(0,|(b,_)|*b);
                if connection_used.checked_add(size)
                    .filter(|n|*n<=self.per_connection_budget).is_none(){
                    Err(QueueReject::ConnectionFull)
                }else{
                    let queue=state.pending.entry(token).or_default();
                    queue.items.push_back(entry.take().expect("admitted pending"));
                    queue.remaining+=size;
                    state.total+=size;
                    state.messages+=1;
                    Ok(())
                }
            }
        };
        match result{
            Ok(())=>Ok(()),
            Err(reason)=>{
                let rejected=entry.take().expect("rejected pending");
                Err(RejectedWrite{reason,bytes:rejected.bytes,pin:rejected.pin})
            }
        }
    }
    /// Perform bounded, actual nonblocking write syscalls with the
    /// exact same registered socket lease. No Guest callback executes
    /// under the queue lock. Completed native pins are released AFTER
    /// releasing the queue lock.
    pub fn flush(
        &self,token:EpollToken,lease:&EpollSocketLease
    )->io::Result<FlushReport>{
        if lease.token()!=token{
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                                      "mismatched native socket lease"));
        }
        let mut queue={
            let mut state=lock(&self.state);
            if state.closed{return Err(io::Error::other("write queue closed"));}
            if state.flushing.contains_key(&token){
                let remaining=state.pending.get(&token).map_or(0,|q|q.remaining)
                    + state.flushing.get(&token).map_or(0,|(b,_)|*b);
                return Ok(FlushReport{written:0,completed:0,blocked:true,remaining});
            }
            let queue=state.pending.remove(&token).unwrap_or_default();
            if queue.items.is_empty(){
                return Ok(FlushReport{written:0,completed:0,blocked:false,remaining:0});
            }
            state.flushing.insert(token,(queue.remaining,queue.items.len()));
            queue
        };
        // Release the global queue mutex while performing nonblocking write syscalls.
        // Per-token `flushing` prevents overtaking while allowing other tokens to enqueue/flush.
        let mut completed=Vec::new();
        let mut written=0usize;
        let mut blocked=false;
        let mut failure=None;
        let mut interruptions=0usize;
        while written<self.turn_budget{
            let Some(front)=queue.items.front_mut() else{break;};
            let chunk=(self.turn_budget-written).min(front.remaining());
            match lease.write_nonblocking(
                &front.bytes[front.offset..front.offset+chunk]
            ){
                Ok(0)=>{
                    failure=Some(io::Error::new(
                        io::ErrorKind::WriteZero,"native epoll TCP write zero"
                    ));
                    break;
                }
                Ok(size)=>{
                    front.offset+=size;
                    written+=size;
                    queue.remaining-=size;
                    interruptions=0;
                    if front.remaining()==0{
                        completed.push(queue.items.pop_front().expect("front"));
                    }
                }
                Err(error) if error.kind()==io::ErrorKind::Interrupted=>{
                    interruptions+=1;
                    if interruptions>=16{blocked=true;break;}
                }
                Err(error) if error.kind()==io::ErrorKind::WouldBlock=>{
                    blocked=true;break;
                }
                Err(error)=>{
                    failure=Some(error);break;
                }
            }
        }
        let count=completed.len();
        let mut discarded=None;
        let remaining={
            let mut state=lock(&self.state);
            state.flushing.remove(&token);
            let cancelled=state.cancelled_while_flushing.remove(&token);
            if state.closed||cancelled{
                discarded=Some(queue);
                state.pending.get(&token).map_or(0,|q|q.remaining)
            }else{
                state.total-=written;
                state.messages-=count;
                if !queue.items.is_empty(){
                    if let Some(newer)=state.pending.get_mut(&token){
                        queue.items.append(&mut newer.items);
                        newer.items=queue.items;
                        newer.remaining+=queue.remaining;
                    }else{
                        state.pending.insert(token,queue);
                    }
                }
                state.pending.get(&token).map_or(0,|q|q.remaining)
            }
        };
        // Native callback/resource destructor work is ALWAYS outside
        // the lock, even when the syscall failed after a partial write.
        drop(completed);
        drop(discarded);
        if let Some(error)=failure{return Err(error);}
        Ok(FlushReport{written,completed:count,blocked,remaining})
    }
    /// Called AFTER a Host has dispatched the readiness event. It
    /// chooses writable interest iff a bounded output queue exists.
    /// The Actor scheduler must never block on the poll thread.
    pub fn flush_and_rearm(
        &self,reactor:&EpollReactor,token:EpollToken
    )->io::Result<FlushReport>{
        let lease=reactor.socket(token)?;
        let result=self.flush(token,&lease)?;
        let eof=lock(&self.state).eof_tokens.contains(&token);
        if !eof{
            reactor.rearm(token,result.interest())?;
        }else if result.remaining!=0{
            reactor.rearm(token,EpollInterest::WRITE)?;
        }
        Ok(result)
    }
    pub fn pending_bytes(&self,token:EpollToken)->usize{
        let state=lock(&self.state);
        state.pending.get(&token).map_or(0,|q|q.remaining)
            + state.flushing.get(&token).map_or(0,|(b,_)|*b)
    }
    pub fn stats(&self)->QueueStats{
        let state=lock(&self.state);
        let mut connections=state.pending.len();
        for token in state.flushing.keys(){
            if !state.pending.contains_key(token){connections+=1;}
        }
        QueueStats{
            connections,pending_bytes:state.total,
            pending_messages:state.messages,closed:state.closed,
        }
    }
    /// Explicit cancellation takes the original queued native buffers
    /// out of the map under mutex, then releases their pins afterward.
    pub fn cancel(&self,token:EpollToken)->usize{
        let (detached,flushing_msgs)={
            let mut state=lock(&self.state);
            state.eof_tokens.remove(&token);
            let queue=state.pending.remove(&token).unwrap_or_default();
            state.total-=queue.remaining;
            state.messages-=queue.items.len();
            let mut flushing_msgs=0usize;
            let flushing_delta=state.flushing.get_mut(&token).map(|entry|{
                let delta=*entry;
                *entry=(0,0);
                delta
            });
            if let Some((fb,fm))=flushing_delta{
                state.cancelled_while_flushing.insert(token);
                state.total-=fb;
                state.messages-=fm;
                flushing_msgs=fm;
            }
            (queue,flushing_msgs)
        };
        let count=detached.items.len()+flushing_msgs;
        drop(detached);
        count
    }
    pub fn shutdown(&self){
        let detached={
            let mut state=lock(&self.state);
            state.closed=true;
            state.total=0;
            state.messages=0;
            state.eof_tokens.clear();
            state.cancelled_while_flushing.clear();
            std::mem::take(&mut state.pending)
        };
        drop(detached);
    }
}
impl Drop for EpollWriteQueue{
    fn drop(&mut self){self.shutdown();}
}

/// A short read turn has a fixed allocation and syscall budget.
/// The Host never waits for a peer to send additional bytes.
pub struct ReadTurn{
    pub received:Vec<u8>,
    pub eof:bool,
    pub would_block:bool,
    pub budget_exhausted:bool,
    pub error:Option<io::Error>,
}
pub struct EpollIoTurn{
    ready:EpollReady,
    pub read:ReadTurn,
    pub write:Option<FlushReport>,
    pub schedule_error:Option<io::Error>,
}
impl EpollIoTurn{
    pub fn token(&self)->EpollToken{self.ready.token}
    pub fn image_version(&self)->Option<u64>{
        self.ready.native_image_version()
    }
    /// Guest-owned buffers and receipt values are moved into a single
    /// pinned Actor message. A mapper panic payload is also destroyed
    /// before the original CodeImage pin becomes reclaimable.
    pub fn dispatch<R>(self,mapper:impl FnOnce(
        EpollToken,bool,bool,bool,ReadTurn,Option<FlushReport>,Option<io::Error>
    )->R)->Result<PinnedResource<R>,EpollError>{
        let Self{ready,read,write,schedule_error}=self;
        ready.dispatch(move|token,readable,writable,closed,error|{
            let read_error=read.error.is_some()||error;
            mapper(token,readable,writable,closed||read.eof,
                   read,write,schedule_error.or_else(||{
                      if read_error{
                          Some(io::Error::other("epoll socket read or kernel event error"))
                      }else{None}
                   }))
        })
    }
}
pub struct EpollIoDriver{
    max_read_bytes:usize,
    read_chunk:usize,
}
impl EpollIoDriver{
    pub fn new(max_read_bytes:usize,read_chunk:usize)->io::Result<Self>{
        if max_read_bytes==0||read_chunk==0||read_chunk>max_read_bytes{
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                                      "invalid epoll read budget"));
        }
        Ok(Self{max_read_bytes,read_chunk})
    }
    fn read_turn(&self,lease:&EpollSocketLease)->ReadTurn{
        let mut turn=ReadTurn{
            received:Vec::new(),eof:false,would_block:false,
            budget_exhausted:false,error:None,
        };
        let mut interruptions=0usize;
        while turn.received.len()<self.max_read_bytes{
            let start=turn.received.len();
            let limit=(self.max_read_bytes-start).min(self.read_chunk);
            // Read straight into initialized spare space in the final buffer.
            // Truncate on every outcome; never publish unreceived bytes.
            turn.received.resize(start+limit,0);
            let result=lease.read_nonblocking(&mut turn.received[start..]);
            match result{
                Ok(0)=>{turn.received.truncate(start);turn.eof=true;break;}
                Ok(bytes)=>{
                    turn.received.truncate(start+bytes);
                    interruptions=0;
                }
                Err(error)=>{
                    turn.received.truncate(start);
                    match error.kind(){
                        io::ErrorKind::WouldBlock=>{turn.would_block=true;break;}
                        io::ErrorKind::Interrupted=>{
                            interruptions+=1;
                            if interruptions>=16{turn.error=Some(error);break;}
                        }
                        _=>{turn.error=Some(error);break;}
                    }
                }
            }
        }
        turn.budget_exhausted=turn.received.len()==self.max_read_bytes;
        turn
    }
    /// Process a Host-owned epoll event; no guest callback is invoked.
    /// Every syscall is short and nonblocking, then readiness is
    /// rearmed with WRITE interest only when bytes remain buffered.
    /// Once returned, all received data stays under the original
    /// EpollReady Callback pin until Actor dispatch/destruction.
    pub fn service(
        &self,reactor:&EpollReactor,queue:&EpollWriteQueue,ready:EpollReady
    )->EpollIoTurn{
        let token=ready.token;
        let mut read=ReadTurn{
            received:Vec::new(),eof:false,would_block:false,
            budget_exhausted:false,error:None
        };
        let mut write=None;
        let mut schedule_error=None;
        match reactor.socket(token){
            Ok(lease)=>{
                if ready.readable||ready.closed{
                    read=self.read_turn(&lease);
                }
                if ready.writable&&read.error.is_none(){
                    match queue.flush(token,&lease){
                        Ok(report)=>write=Some(report),
                        Err(error)=>schedule_error=Some(error),
                    }
                }
                // Do not rearm errored sockets; on half-close (read.eof), still
                // rearm EPOLLOUT if outbound bytes remain queued to flush.
                if read.error.is_none()&&schedule_error.is_none()&&!ready.error{
                    if read.eof {
                        queue.mark_read_eof(token);
                    }
                    let pending=queue.pending_bytes(token)>0;
                    let interest=if !read.eof{
                        Some(if pending{EpollInterest::READ_WRITE}else{EpollInterest::READ})
                    }else if pending{
                        Some(EpollInterest::WRITE)
                    }else{
                        None
                    };
                    if let Some(interest)=interest{
                        if let Err(error)=reactor.rearm(token,interest){
                            schedule_error=Some(error);
                        }else if interest==EpollInterest::READ&&queue.pending_bytes(token)>0{
                            // Close race where enqueue_and_rearm ran between our first
                            // pending_bytes() check and rearm(READ).
                            if let Err(error)=reactor.rearm(token,EpollInterest::READ_WRITE){
                                schedule_error=Some(error);
                            }
                        }
                    }
                }
            }
            Err(error)=>schedule_error=Some(error),
        }
        EpollIoTurn{ready,read,write,schedule_error}
    }
    pub fn poll_turns(
        &self,reactor:&EpollReactor,queue:&EpollWriteQueue,
        timeout:std::time::Duration
    )->io::Result<Vec<EpollIoTurn>>{
        Ok(reactor.poll(timeout)?.into_iter()
            .map(|event|self.service(reactor,queue,event)).collect())
    }
}

/// Accepted queued writes are not rolled back by a rearm failure.
/// The caller must explicitly cancel or retry scheduling the same
/// token, and must NOT resubmit the same native bytes twice.
pub enum ScheduleWriteError{
    Rejected(RejectedWrite),
    AdmittedButRearm(io::Error),
}
impl std::fmt::Debug for ScheduleWriteError{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        match self{
            Self::Rejected(e)=>f.debug_tuple("Rejected").field(e).finish(),
            Self::AdmittedButRearm(e)=>f.debug_tuple("AdmittedButRearm")
                .field(e).finish(),
        }
    }
}
impl EpollWriteQueue{
    /// Atomically admit the bounded write then notify epoll that
    /// EPOLLOUT is required. An admission error gives back the original
    /// bytes and pin; a rearm error leaves data owned by this queue.
    pub fn mark_read_eof(&self, token: EpollToken) {
        let mut state = lock(&self.state);
        state.eof_tokens.insert(token);
    }
    pub fn enqueue_and_rearm(
        &self,reactor:&EpollReactor,token:EpollToken,
        bytes:Vec<u8>,pin:Option<ImagePin>
    )->Result<(),ScheduleWriteError>{
        self.enqueue(token,bytes,pin).map_err(ScheduleWriteError::Rejected)?;
        let eof = lock(&self.state).eof_tokens.contains(&token);
        let interest = if eof { EpollInterest::WRITE } else { EpollInterest::READ_WRITE };
        reactor.rearm(token,interest)
            .map_err(ScheduleWriteError::AdmittedButRearm)
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::io::Read;
    use std::net::{TcpListener,TcpStream};
    use std::sync::Arc;
    use std::time::Duration;
    use cel_code_lifetime::CodeImage;
    use cel_lifecycle::ResidencyRegistry;

    #[test]
    fn partial_native_send_preserves_fifo_and_image_until_last_byte(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer,_)=listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let residency=ResidencyRegistry::new();
        let id=[211u8;32];
        residency.register(Arc::new(CodeImage::new(211,id,1,()))).unwrap();
        let poll=EpollReactor::new(1,8).unwrap();
        let token=poll.register_pinned(client,EpollInterest::WRITE,
            residency.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let queue=EpollWriteQueue::new(64,32,32,3).unwrap();
        queue.enqueue(token,b"hello".to_vec(),
            Some(residency.pin(id,RetainReason::NativeIo).unwrap())).unwrap();
        queue.enqueue(token,b"world".to_vec(),
            Some(residency.pin(id,RetainReason::NativeIo).unwrap())).unwrap();
        let lease=poll.socket(token).unwrap();
        assert_eq!(residency.pins(id),Ok(4));
        let first=queue.flush(token,&lease).unwrap();
        assert_eq!(first.written,3);
        assert_eq!(first.completed,0);
        assert_eq!(first.remaining,7);
        assert_eq!(queue.stats().pending_bytes,7);
        let second=queue.flush(token,&lease).unwrap();
        assert_eq!(second.written,3);
        assert_eq!(second.completed,1);
        assert_eq!(second.remaining,4);
        while queue.pending_bytes(token)>0{
            queue.flush(token,&lease).unwrap();
        }
        let mut bytes=[0u8;10];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes,b"helloworld");
        assert_eq!(queue.stats().pending_messages,0);
        poll.unregister(token).unwrap();
        drop(lease);
        assert!(residency.reclaim(id));
    }
    #[test]
    fn queue_quota_rejects_without_dropping_original_native_pin(){
        let registry=ResidencyRegistry::new();
        let id=[212u8;32];
        registry.register(Arc::new(CodeImage::new(212,id,1,()))).unwrap();
        let queue=EpollWriteQueue::new(16,8,8,4).unwrap();
        let token=EpollToken{slot:1,generation:1};
        queue.enqueue(token,vec![1;8],
            Some(registry.pin(id,RetainReason::NativeIo).unwrap())).unwrap();
        let rejected=queue.enqueue(token,vec![2;8],
            Some(registry.pin(id,RetainReason::NativeIo).unwrap())).unwrap_err();
        assert_eq!(rejected.reason,QueueReject::ConnectionFull);
        assert_eq!(rejected.bytes,vec![2;8]);
        assert_eq!(registry.pins(id),Ok(2));
        drop(rejected);
        assert_eq!(registry.pins(id),Ok(1));
        assert_eq!(queue.cancel(token),1);
        assert_eq!(registry.pins(id),Ok(0));
        assert!(registry.reclaim(id));
    }
    #[test]
    fn epoll_write_pending_counters_match_partial_flush_and_reuse(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer,_)=listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let epoll=EpollReactor::new(1,8).unwrap();
        let token=epoll.register(client,EpollInterest::WRITE).unwrap();
        let queue=EpollWriteQueue::new(1024,512,128,3).unwrap();
        for i in 0..128u8{queue.enqueue(token,vec![i;4],None).unwrap();}
        assert_eq!(queue.pending_bytes(token),512);
        assert_eq!(queue.enqueue(token,vec![0],None).unwrap_err().reason,QueueReject::ConnectionFull);
        let lease=epoll.socket(token).unwrap();
        let report=queue.flush(token,&lease).unwrap();
        assert_eq!((report.written,report.completed,report.remaining),(3,0,509));
        assert_eq!(queue.stats().pending_bytes,509);
        queue.enqueue(token,vec![99;3],None).unwrap();
        assert_eq!(queue.pending_bytes(token),512);
        let mut sent=[1u8;3];peer.read_exact(&mut sent).unwrap();
        assert_eq!(sent,[0;3]);
        assert_eq!(queue.cancel(token),129);
        assert_eq!(queue.stats().pending_bytes,0);
        assert_eq!(queue.stats().pending_messages,0);
        queue.enqueue(token,vec![5;4],None).unwrap();
        assert_eq!(queue.pending_bytes(token),4);
        assert_eq!(queue.cancel(token),1);
        epoll.unregister(token).unwrap();
    }
    #[test]
    fn cancel_and_shutdown_recover_all_queue_memory(){
        let queue=EpollWriteQueue::new(64,32,16,8).unwrap();
        let first=EpollToken{slot:1,generation:1};
        let second=EpollToken{slot:2,generation:1};
        queue.enqueue(first,vec![4;16],None).unwrap();
        queue.enqueue(second,vec![6;12],None).unwrap();
        assert_eq!(queue.stats().pending_bytes,28);
        assert_eq!(queue.cancel(first),1);
        assert_eq!(queue.stats().pending_bytes,12);
        queue.shutdown();
        assert_eq!(queue.stats().pending_bytes,0);
        assert_eq!(queue.stats().pending_messages,0);
        assert!(queue.stats().closed);
        assert_eq!(queue.enqueue(second,vec![1],None).unwrap_err().reason,
                   QueueReject::Closed);
    }

    #[test]
    fn native_epoll_full_duplex_read_write_turns_are_bounded_and_pinned(){
        use std::io::Write;
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer,_)=listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let residency=ResidencyRegistry::new();
        let id=[213u8;32];
        residency.register(Arc::new(CodeImage::new(213,id,1,()))).unwrap();
        let epoll=EpollReactor::new(1,16).unwrap();
        let token=epoll.register_pinned(client,EpollInterest::READ_WRITE,
            residency.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let queue=EpollWriteQueue::new(256,128,64,3).unwrap();
        let driver=EpollIoDriver::new(6,3).unwrap();
        queue.enqueue_and_rearm(&epoll,token,b"response".to_vec(),
            Some(residency.pin(id,RetainReason::NativeIo).unwrap())).unwrap();
        peer.write_all(b"request").unwrap();
        let mut read_data=Vec::new();
        let mut protected=None;
        let mut written=0usize;
        for _ in 0..30{
            let turns=driver.poll_turns(&epoll,&queue,Duration::from_millis(100))
                .unwrap();
            for turn in turns{
                assert_eq!(turn.token(),token);
                assert_eq!(turn.image_version(),Some(213));
                assert!(turn.schedule_error.is_none());
                assert!(turn.read.error.is_none());
                assert!(!turn.read.eof);
                assert!(turn.read.received.len()<=6);
                if let Some(report)=&turn.write{
                    assert!(report.written<=3);
                    written+=report.written;
                }
                if !turn.read.received.is_empty(){
                    // TCP may split the request across readiness turns.
                    // Preserve the entire stream in delivery order and hold
                    // one real payload's callback pin through unregister.
                    read_data.extend_from_slice(&turn.read.received);
                    let message=turn.dispatch(|_,_,_,_,read,_,_|read.received)
                        .unwrap();
                    if protected.is_none(){protected=Some(message);}
                }
            }
            if read_data.len()>=b"request".len()&&queue.pending_bytes(token)==0{
                break;
            }
        }
        assert_eq!(read_data,b"request");
        assert_eq!(written,b"response".len());
        assert_eq!(queue.pending_bytes(token),0);
        let mut response=[0u8;8];
        peer.read_exact(&mut response).unwrap();
        assert_eq!(&response,b"response");
        let protected=protected.expect("no pinned native epoll read message");
        epoll.unregister(token).unwrap();
        assert_eq!(queue.cancel(token),0);
        assert!(!residency.reclaim(id));
        drop(protected);
        assert!(residency.reclaim(id));
    }
    #[test]
    fn accepted_write_without_readiness_rearm_is_identifiably_owned(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer,_)=listener.accept().unwrap();
        let epoll=EpollReactor::new(1,8).unwrap();
        let token=epoll.register(client,EpollInterest::READ).unwrap();
        let queue=EpollWriteQueue::new(32,16,16,8).unwrap();
        epoll.unregister(token).unwrap();
        let outcome=queue.enqueue_and_rearm(&epoll,token,b"hello".to_vec(),None)
            .unwrap_err();
        assert!(matches!(outcome,ScheduleWriteError::AdmittedButRearm(_)));
        assert_eq!(queue.pending_bytes(token),5);
        assert_eq!(queue.cancel(token),1);
        assert_eq!(queue.stats().pending_bytes,0);
    }
    #[test]
    fn read_turn_terminates_on_budget_even_when_peer_has_more_bytes(){
        use std::io::Write;
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer,_)=listener.accept().unwrap();
        let epoll=EpollReactor::new(1,8).unwrap();
        let token=epoll.register(client,EpollInterest::READ).unwrap();
        let driver=EpollIoDriver::new(4,2).unwrap();
        let queue=EpollWriteQueue::new(32,16,16,4).unwrap();
        peer.write_all(b"abcdefgh").unwrap();
        let mut first=driver.poll_turns(&epoll,&queue,Duration::from_secs(2))
            .unwrap();
        assert_eq!(first.len(),1);
        let turn=first.remove(0);
        assert_eq!(turn.read.received,b"abcd");
        assert!(turn.read.budget_exhausted);
        let mut second=driver.poll_turns(&epoll,&queue,Duration::from_secs(2))
            .unwrap();
        assert_eq!(second.len(),1);
        assert_eq!(second.remove(0).read.received,b"efgh");
        epoll.unregister(token).unwrap();
    }
}
