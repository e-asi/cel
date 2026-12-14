//! Linux native epoll readiness engine with generation-safe socket IDs.
//!
//! Unlike IOCP, epoll reports *readiness*, not final kernel ownership of
//! an asynchronous buffer. Every actual read/write is a short nonblocking
//! syscall, and its NativeIo pin must live through that syscall. All
//! callback/Actor results hold an independently reclassified Callback pin.
//! This module is a low-level Host mechanism, not yet default EchoServer.
#![cfg(target_os="linux")]

use std::io::{self,Read,Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd,FromRawFd,OwnedFd};
use std::panic::{catch_unwind,AssertUnwindSafe};
use std::ptr;
use std::sync::{Arc,Mutex,MutexGuard};
use std::time::Duration;
use cel_lifecycle::{ImagePin,PinnedResource,RetainReason};

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
    m.lock().unwrap_or_else(|p|p.into_inner())
}
fn invalid()->io::Error{
    io::Error::new(io::ErrorKind::InvalidInput,"invalid epoll token")
}
fn closed()->io::Error{io::Error::other("epoll reactor stopped")}
fn last_error()->io::Error{io::Error::last_os_error()}

#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct EpollToken{pub slot:u32,pub generation:u32}
impl EpollToken{
    fn encode(self)->u64{((self.generation as u64)<<32)|(self.slot as u64)}
    fn decode(value:u64)->Self{
        Self{slot:value as u32,generation:(value>>32) as u32}
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct EpollInterest{pub readable:bool,pub writable:bool}
impl EpollInterest{
    pub const READ:Self=Self{readable:true,writable:false};
    pub const WRITE:Self=Self{readable:false,writable:true};
    pub const READ_WRITE:Self=Self{readable:true,writable:true};
    fn flags(self)->io::Result<u32>{
        if !self.readable&&!self.writable{return Err(invalid());}
        let mut events=(libc::EPOLLONESHOT|libc::EPOLLRDHUP) as u32;
        if self.readable{events|=libc::EPOLLIN as u32;}
        if self.writable{events|=libc::EPOLLOUT as u32;}
        Ok(events)
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum EpollError{NoNativePin,CallbackPanicked}
/// A registered socket lease protects both its native CodeImage and
/// the short read/write syscalls against a concurrent unregister.
/// The kernel fd is NOT exposed as a bare Arc that could outlive its
/// original old-image residency guarantee.
struct SocketGate{active:Mutex<bool>}
pub struct EpollSocketLease{
    token:EpollToken,
    stream:Arc<TcpStream>,
    gate:Arc<SocketGate>,
    pin:Option<ImagePin>,
}
impl EpollSocketLease{
    pub fn token(&self)->EpollToken{self.token}
    pub fn native_image_version(&self)->Option<u64>{
        self.pin.as_ref().map(|pin|pin.code().version)
    }
    pub fn read_nonblocking(&self,bytes:&mut [u8])->io::Result<usize>{
        let active=lock(&self.gate.active);
        if !*active{return Err(closed());}
        // Stream is held under a strong Arc and the precise CodeImage
        // pin is held by this lease through the entire syscall.
        let mut stream=&*self.stream;
        stream.read(bytes)
    }
    pub fn write_nonblocking(&self,bytes:&[u8])->io::Result<usize>{
        let active=lock(&self.gate.active);
        if !*active{return Err(closed());}
        let mut stream=&*self.stream;
        stream.write(bytes)
    }
}
impl Drop for EpollSocketLease{
    fn drop(&mut self){
        // The Arc<TcpStream> field is dropped before the pin field
        // (declaration order), keeping native drop glue protected.
    }
}
pub struct EpollReady{
    pub token:EpollToken,
    pub readable:bool,
    pub writable:bool,
    pub closed:bool,
    pub error:bool,
    // Independent result pin: unregister/rearm can retire the socket
    // while Actor delivery and Guest destructor glue are still running.
    guard:Option<ImagePin>,
}
impl EpollReady{
    pub fn native_image_version(&self)->Option<u64>{
        self.guard.as_ref().map(|guard|guard.code().version)
    }
    pub fn dispatch<R>(
        self,callback:impl FnOnce(EpollToken,bool,bool,bool,bool)->R
    )->Result<PinnedResource<R>,EpollError>{
        let Self{token,readable,writable,closed,error,guard}=self;
        let guard=guard.ok_or(EpollError::NoNativePin)?;
        let result=catch_unwind(AssertUnwindSafe(||callback(
            token,readable,writable,closed,error
        )));
        match result{
            Ok(value)=>Ok(PinnedResource::new(value,guard)),
            Err(payload)=>{
                // Native panic payload destructor executes while pinned.
                drop(payload);
                drop(guard);
                Err(EpollError::CallbackPanicked)
            }
        }
    }
}
struct Slot{
    generation:u32,
    stream:Option<Arc<TcpStream>>,
    pin:Option<ImagePin>,
    armed:bool,
    interest:EpollInterest,
    gate:Arc<SocketGate>,
}
struct State{
    slots:Vec<Slot>,
    free:Vec<u32>,
    active:usize,
    stopped:bool,
}
pub struct EpollReactor{
    fd:OwnedFd,
    state:Mutex<State>,
    capacity:usize,
    batch:usize,
}
impl EpollReactor{
    pub fn new(capacity:usize,batch:usize)->io::Result<Self>{
        if capacity==0||batch==0||batch>4096||
           capacity>u32::MAX as usize{
            return Err(invalid());
        }
        let fd=unsafe{libc::epoll_create1(libc::EPOLL_CLOEXEC)};
        if fd<0{return Err(last_error());}
        // SAFETY: epoll_create1 returned a new uniquely owned fd.
        let fd=unsafe{OwnedFd::from_raw_fd(fd)};
        Ok(Self{
            fd,state:Mutex::new(State{
                slots:Vec::new(),free:Vec::new(),
                active:0,stopped:false,
            }),
            capacity,batch,
        })
    }
    pub fn register(
        &self,stream:TcpStream,interest:EpollInterest
    )->io::Result<EpollToken>{
        self.register_owned(stream,interest,None)
            .map_err(|(error,_stream)|error)
    }
    pub fn register_pinned(
        &self,stream:TcpStream,interest:EpollInterest,pin:ImagePin
    )->io::Result<EpollToken>{
        self.register_owned(stream,interest,Some(pin))
            .map_err(|(error,_stream)|error)
    }
    /// Retain the actual socket when admission fails, just as the
    /// Windows AcceptEx -> IOCP handoff path does.
    pub fn register_owned(
        &self,stream:TcpStream,interest:EpollInterest,pin:Option<ImagePin>
    )->Result<EpollToken,(io::Error,TcpStream)>{
        let flags=match interest.flags(){
            Ok(flags)=>flags,
            Err(error)=>return Err((error,stream)),
        };
        if let Some(ref pin)=pin{
            if pin.reason()!=RetainReason::NativeIo{
                return Err((invalid(),stream));
            }
        }
        if let Err(error)=stream.set_nonblocking(true){
            return Err((error,stream));
        }
        let mut state=lock(&self.state);
        if state.stopped{return Err((closed(),stream));}
        if state.active>=self.capacity{
            return Err((io::Error::new(io::ErrorKind::WouldBlock,
                    "epoll socket capacity"),stream));
        }
        let mut reused=None;
        while let Some(&slot)=state.free.last(){
            let previous=&state.slots[slot as usize];
            if let Some(next)=previous.generation.checked_add(1){
                reused=Some((slot,next));
                break;
            }
            // Permanently retire exhausted generation slots instead of wedging register().
            state.free.pop();
        }
        let (slot,generation)=if let Some(pair)=reused{
            pair
        }else{
            let slot=match u32::try_from(state.slots.len()){
                Ok(slot)=>slot,
                Err(_)=>return Err((invalid(),stream)),
            };
            (slot,1)
        };
        let token=EpollToken{slot,generation};
        let mut kernel=libc::epoll_event{events:flags,u64:token.encode()};
        let status=unsafe{
            libc::epoll_ctl(self.fd.as_raw_fd(),libc::EPOLL_CTL_ADD,
                            stream.as_raw_fd(),&mut kernel)
        };
        if status!=0{return Err((last_error(),stream));}
        if state.free.last().copied()==Some(slot){state.free.pop();}
        let entry=Slot{
            generation,stream:Some(Arc::new(stream)),
            pin,armed:true,interest,
            gate:Arc::new(SocketGate{active:Mutex::new(true)}),
        };
        if slot as usize==state.slots.len(){state.slots.push(entry);}
        else{state.slots[slot as usize]=entry;}
        state.active+=1;
        Ok(token)
    }
    fn lookup(
        state:&mut State,token:EpollToken
    )->io::Result<&mut Slot>{
        let slot=state.slots.get_mut(token.slot as usize)
            .ok_or_else(invalid)?;
        if slot.generation!=token.generation||slot.stream.is_none(){
            return Err(invalid());
        }
        Ok(slot)
    }
    /// EPOLLONESHOT means a caller must explicitly rearm after draining
    /// a socket to EAGAIN; no spurious concurrent handlers per token.
    pub fn rearm(&self,token:EpollToken,interest:EpollInterest)
    ->io::Result<()>{
        let flags=interest.flags()?;
        let mut state=lock(&self.state);
        if state.stopped{return Err(closed());}
        let slot=Self::lookup(&mut state,token)?;
        let fd=slot.stream.as_ref().unwrap().as_raw_fd();
        let mut kernel=libc::epoll_event{events:flags,u64:token.encode()};
        let status=unsafe{
            libc::epoll_ctl(self.fd.as_raw_fd(),libc::EPOLL_CTL_MOD,
                            fd,&mut kernel)
        };
        if status!=0{return Err(last_error());}
        slot.interest=interest;
        slot.armed=true;
        Ok(())
    }
    /// Lease one connected socket with a strong version pin; callers
    /// can perform real short read/write syscalls outside the registry
    /// mutex. The per-socket gate prevents new I/O after unregister.
    pub fn socket(&self,token:EpollToken)->io::Result<EpollSocketLease>{
        let mut state=lock(&self.state);
        if state.stopped{return Err(closed());}
        let slot=Self::lookup(&mut state,token)?;
        Ok(EpollSocketLease{
            token,
            stream:Arc::clone(slot.stream.as_ref().unwrap()),
            gate:Arc::clone(&slot.gate),
            pin:slot.pin.clone(),
        })
    }
    /// Remove the fd from the kernel registry before dropping the TCP
    /// socket or old native image. Stale queued events fail generation
    /// and active-slot checks.
    pub fn unregister(&self,token:EpollToken)->io::Result<bool>{
        let detached={
            let mut state=lock(&self.state);
            let slot=Self::lookup(&mut state,token)?;
            let mut live=lock(&slot.gate.active);
            let fd=slot.stream.as_ref().unwrap().as_raw_fd();
            let status=unsafe{
                libc::epoll_ctl(self.fd.as_raw_fd(),libc::EPOLL_CTL_DEL,
                                fd,ptr::null_mut())
            };
            if status!=0{return Err(last_error());}
            // Keep the SAME per-connection gate held through both
            // deletion and revocation: no read/write can slip between.
            *live=false;
            drop(live);
            let pin=slot.pin.take();
            let stream=slot.stream.take();
            state.free.push(token.slot);
            state.active-=1;
            (stream,pin)
        };
        // CodeImage guest destructor and socket Drop outside state lock.
        drop(detached);
        Ok(true)
    }
    /// Wait for readiness only. EPOLLONESHOT prevents repeat delivery
    /// until Host rearm; no raw socket I/O occurs in this function.
    pub fn poll(&self,timeout:Duration)->io::Result<Vec<EpollReady>>{
        thread_local!{
            static EVENTS:std::cell::RefCell<Vec<libc::epoll_event>>=const{std::cell::RefCell::new(Vec::new())};
        }
        let mut ready=Vec::new();
        EVENTS.with(|cell|{
            let mut events=cell.borrow_mut();
            self.poll_into(timeout,&mut events,&mut ready)
        })?;
        Ok(ready)
    }
    /// Wait for readiness reusing caller-supplied scratch buffers (N-01).
    pub fn poll_into(
        &self,
        timeout:Duration,
        events:&mut Vec<libc::epoll_event>,
        ready:&mut Vec<EpollReady>,
    )->io::Result<()>{
        ready.clear();
        if events.len()<self.batch{
            events.resize(self.batch,libc::epoll_event{events:0,u64:0});
        }
        let millis=if timeout.is_zero(){0}else{timeout.as_millis().max(1).min(i32::MAX as u128) as i32};
        let count=unsafe{
            libc::epoll_wait(
                self.fd.as_raw_fd(),events.as_mut_ptr(),
                self.batch as i32,millis,
            )
        };
        if count<0{
            let error=last_error();
            if error.kind()==io::ErrorKind::Interrupted{return Ok(());}
            return Err(error);
        }
        let mut state=lock(&self.state);
        ready.reserve(count as usize);
        for event in events.iter().take(count as usize){
            // libc::epoll_event is packed on Linux. Never form an
            // unaligned reference to its u64 payload field.
            let encoded=unsafe{ptr::addr_of!(event.u64).read_unaligned()};
            let token=EpollToken::decode(encoded);
            let Some(slot)=state.slots.get_mut(token.slot as usize) else{continue;};
            if slot.generation!=token.generation||
               slot.stream.is_none()||!slot.armed{continue;}
            slot.armed=false;
            let bits=event.events;
            let guard=slot.pin.as_ref().map(|pin|
                pin.reclassify(RetainReason::Callback)
            );
            ready.push(EpollReady{
                token,
                readable:(bits&(libc::EPOLLIN as u32))!=0,
                writable:(bits&(libc::EPOLLOUT as u32))!=0,
                closed:(bits&((libc::EPOLLRDHUP|libc::EPOLLHUP) as u32))!=0,
                error:(bits&(libc::EPOLLERR as u32))!=0,
                guard,
            });
        }
        Ok(())
    }
    pub fn active(&self)->usize{lock(&self.state).active}
    pub fn is_stopped(&self)->bool{lock(&self.state).stopped}
    /// Close all registered sockets, not just admission. Outstanding
    /// EpollReady values independently keep the old native image live.
    pub fn shutdown(&self){
        let resources={
            let mut state=lock(&self.state);
            state.stopped=true;
            let mut resources=Vec::new();
            let mut freed=Vec::new();
            for (index,slot) in state.slots.iter_mut().enumerate(){
                if let Some(stream)=slot.stream.take(){
                    let mut live=lock(&slot.gate.active);
                    *live=false;
                    unsafe{
                        let _=libc::epoll_ctl(
                            self.fd.as_raw_fd(),libc::EPOLL_CTL_DEL,
                            stream.as_raw_fd(),ptr::null_mut()
                        );
                    }
                    drop(live);
                    resources.push((stream,slot.pin.take()));
                    slot.armed=false;
                    freed.push(index as u32);
                }
            }
            state.free.extend(freed);
            state.active=0;
            resources
        };
        drop(resources);
    }
}
impl Drop for EpollReactor{
    fn drop(&mut self){self.shutdown();}
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::net::TcpListener;
    use std::io::Write;
    use cel_code_lifetime::CodeImage;
    use cel_lifecycle::ResidencyRegistry;

    #[test]
    fn epoll_one_shot_generation_and_pinned_guest_event(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer,_)=listener.accept().unwrap();
        let registry=ResidencyRegistry::new();
        let id=[201u8;32];
        registry.register(Arc::new(CodeImage::new(201,id,1,()))).unwrap();
        let epoll=EpollReactor::new(1,32).unwrap();
        let token=epoll.register_pinned(client,EpollInterest::WRITE,
            registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let events=epoll.poll(Duration::from_secs(2)).unwrap();
        assert_eq!(events.len(),1);
        let event=events.into_iter().next().unwrap();
        assert_eq!(event.token,token);
        assert!(event.writable);
        assert_eq!(event.native_image_version(),Some(201));
        assert_eq!(registry.pins(id),Ok(2));
        epoll.unregister(token).unwrap();
        assert_eq!(registry.pins(id),Ok(1));
        let guarded=event.dispatch(|_,_,writable,_,_|writable).unwrap();
        assert!(*guarded.get());
        drop(guarded);
        assert!(registry.reclaim(id));
    }


    #[test]
    fn stale_slot_generation_cannot_address_replacement_tcp_connection(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let first=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_first_peer,_)=listener.accept().unwrap();
        let epoll=EpollReactor::new(1,8).unwrap();
        let old=epoll.register(first,EpollInterest::WRITE).unwrap();
        epoll.unregister(old).unwrap();
        let next=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_second_peer,_)=listener.accept().unwrap();
        let replacement=epoll.register(next,EpollInterest::WRITE).unwrap();
        assert_eq!(old.slot,replacement.slot);
        assert_ne!(old.generation,replacement.generation);
        assert!(epoll.socket(old).is_err());
        assert!(epoll.rearm(old,EpollInterest::WRITE).is_err());
        let ready=epoll.poll(Duration::from_secs(2)).unwrap();
        assert!(ready.iter().all(|event|event.token==replacement));
        epoll.unregister(replacement).unwrap();
        assert_eq!(epoll.active(),0);
    }
    #[test]
    fn no_native_image_cannot_dispatch_guest_callback(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer,_)=listener.accept().unwrap();
        let epoll=EpollReactor::new(1,8).unwrap();
        epoll.register(client,EpollInterest::WRITE).unwrap();
        let mut ready=epoll.poll(Duration::from_secs(2)).unwrap();
        assert_eq!(ready.len(),1);
        let event=ready.remove(0);
        assert_eq!(event.native_image_version(),None);
        assert!(matches!(
            event.dispatch(|_,_,_,_,_|()),
            Err(EpollError::NoNativePin)
        ));
        epoll.shutdown();
        assert_eq!(epoll.active(),0);
    }

    #[test]
    fn leased_nonblocking_tcp_io_survives_reactor_retirement_without_unpinned_code(){
        use std::io::Read;
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer,_)=listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let registry=ResidencyRegistry::new();
        let id=[204u8;32];
        registry.register(Arc::new(CodeImage::new(204,id,1,()))).unwrap();
        let poll=EpollReactor::new(1,8).unwrap();
        let token=poll.register_pinned(client,EpollInterest::READ_WRITE,
            registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let lease=poll.socket(token).unwrap();
        assert_eq!(lease.native_image_version(),Some(204));
        assert_eq!(lease.write_nonblocking(b"lease-data").unwrap(),10);
        let mut bytes=[0u8;10];
        peer.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes,b"lease-data");
        poll.unregister(token).unwrap();
        assert_eq!(registry.pins(id),Ok(1));
        assert!(lease.write_nonblocking(b"late").is_err());
        assert!(!registry.reclaim(id));
        drop(lease);
        assert!(registry.reclaim(id));
    }
    #[test]
    fn real_epoll_recv_reads_short_syscall_and_rearms_oneshot(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut peer,_)=listener.accept().unwrap();
        let poll=EpollReactor::new(1,8).unwrap();
        let token=poll.register(client,EpollInterest::READ).unwrap();
        peer.write_all(b"hello epoll").unwrap();
        let ready=poll.poll(Duration::from_secs(2)).unwrap();
        assert_eq!(ready.len(),1);
        assert!(ready[0].readable);
        let lease=poll.socket(token).unwrap();
        let mut data=[0u8;32];
        let n=lease.read_nonblocking(&mut data).unwrap();
        assert_eq!(&data[..n],b"hello epoll");
        assert!(matches!(lease.read_nonblocking(&mut data),
            Err(ref e) if e.kind()==io::ErrorKind::WouldBlock));
        poll.rearm(token,EpollInterest::READ).unwrap();
        peer.write_all(b"next").unwrap();
        let ready=poll.poll(Duration::from_secs(2)).unwrap();
        assert_eq!(ready.len(),1);
        let n=lease.read_nonblocking(&mut data).unwrap();
        assert_eq!(&data[..n],b"next");
        drop(lease);
        poll.unregister(token).unwrap();
    }
    #[test]
    fn epoll_shutdown_retains_a_cloned_ready_callback_pin(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer,_)=listener.accept().unwrap();
        let registry=ResidencyRegistry::new();
        let id=[202u8;32];
        registry.register(Arc::new(CodeImage::new(202,id,1,()))).unwrap();
        let epoll=EpollReactor::new(2,16).unwrap();
        let token=epoll.register_pinned(client,EpollInterest::WRITE,
            registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let mut events=epoll.poll(Duration::from_secs(2)).unwrap();
        assert_eq!(events.len(),1);
        assert_eq!(events[0].token,token);
        epoll.shutdown();
        assert_eq!(epoll.active(),0);
        assert!(epoll.is_stopped());
        assert!(!registry.reclaim(id));
        drop(events.pop().unwrap());
        assert!(registry.reclaim(id));
    }

    #[test]
    fn epoll_accepts_both_readiness_and_one_shot_rearm(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server,_)=listener.accept().unwrap();
        let epoll=EpollReactor::new(2,16).unwrap();
        let token=epoll.register(client,EpollInterest::READ_WRITE).unwrap();
        let ready=epoll.poll(Duration::from_secs(2)).unwrap();
        assert_eq!(ready.len(),1);
        assert!(ready[0].writable);
        epoll.rearm(token,EpollInterest::READ).unwrap();
        server.write_all(b"hello").unwrap();
        let ready=epoll.poll(Duration::from_secs(2)).unwrap();
        assert_eq!(ready.len(),1);
        assert!(ready[0].readable);
        assert_eq!(ready[0].token,token);
        epoll.unregister(token).unwrap();
        assert_eq!(epoll.active(),0);
    }
}
