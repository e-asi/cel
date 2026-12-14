//! Bounded Windows AcceptEx listener with a private IOCP completion port.
//!
//! The listener port is distinct from the full-duplex IocpWriter port.
//! AcceptEx creates a connected socket but does not associate that socket
//! with a different IOCP; register_owned() performs that one-time handoff.
//! An accepted socket NEVER becomes Guest/native-owned without a separate
//! Callback-classified CodeImage pin at the Actor boundary.

use std::cell::UnsafeCell;
use std::collections::{HashMap,VecDeque};
use std::ffi::c_void;
use std::io;
use std::mem::{self,size_of};
use std::net::{SocketAddr,TcpListener,TcpStream};
use std::os::windows::io::{AsRawSocket,FromRawSocket};
use std::ptr;
use std::sync::{Arc,Mutex,MutexGuard};
use std::time::{Duration,Instant};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    CloseHandle,GetLastError,HANDLE,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET,AF_INET6,IPPROTO_TCP,SOCK_STREAM,SOL_SOCKET,
    SO_UPDATE_ACCEPT_CONTEXT,INVALID_SOCKET,WSA_FLAG_OVERLAPPED,
    WSAGetLastError,WSAIoctl,WSASocketW,setsockopt,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx,CreateIoCompletionPort,GetQueuedCompletionStatus,OVERLAPPED,
};
use super::windows_iocp::{IocpWriter,SocketId};

const SIO_GET_EXTENSION_FUNCTION_POINTER:u32=0xC8000006;
const ACCEPTEX_GUID:GUID=GUID{
    data1:0xb5367df1,data2:0xcbac,data3:0x11cf,
    data4:[0x95,0xca,0x00,0x80,0x5f,0x48,0xa1,0x92],
};
const IO_PENDING:i32=997;
const CANCELLED:i32=995;
const WAIT_TIMEOUT:i32=258;
// sockaddr_storage max (128 bytes) plus the documented 16-byte margin.
const ACCEPT_ADDR_BYTES:u32=144;
const ACCEPT_BUFFER_BYTES:usize=(ACCEPT_ADDR_BYTES as usize)*2;

type AcceptExFn=unsafe extern "system" fn(
    usize,usize,*mut c_void,u32,u32,u32,*mut u32,*mut OVERLAPPED
)->i32;
fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
    m.lock().unwrap_or_else(|poison|poison.into_inner())
}
fn invalid()->io::Error{
    io::Error::new(io::ErrorKind::InvalidInput,"invalid AcceptEx configuration")
}
fn stopped()->io::Error{io::Error::other("AcceptEx listener stopped")}
fn winsock_error()->io::Error{
    io::Error::from_raw_os_error(unsafe{WSAGetLastError()})
}
fn lookup_accept_ex(listener:&TcpListener)->io::Result<AcceptExFn>{
    let mut fn_pointer:usize=0;
    let mut returned=0u32;
    let status=unsafe{
        WSAIoctl(
            listener.as_raw_socket() as usize,
            SIO_GET_EXTENSION_FUNCTION_POINTER,
            &ACCEPTEX_GUID as *const GUID as *const c_void,
            size_of::<GUID>() as u32,
            &mut fn_pointer as *mut usize as *mut c_void,
            size_of::<usize>() as u32,
            &mut returned,ptr::null_mut(),None,
        )
    };
    if status!=0{return Err(winsock_error());}
    if returned!=size_of::<usize>() as u32||fn_pointer==0{
        return Err(io::Error::other("WSAIoctl returned invalid AcceptEx entry"));
    }
    // SAFETY: WSAIoctl returned the provider's AcceptEx function pointer
    // for this listening socket, with the documented WINAPI signature.
    Ok(unsafe{mem::transmute::<usize,AcceptExFn>(fn_pointer)})
}
fn new_accept_socket(ipv6:bool)->io::Result<TcpStream>{
    let family=if ipv6{AF_INET6 as i32}else{AF_INET as i32};
    let handle=unsafe{
        WSASocketW(family,SOCK_STREAM,IPPROTO_TCP,
                   ptr::null(),0,WSA_FLAG_OVERLAPPED)
    };
    if handle==INVALID_SOCKET{return Err(winsock_error());}
    // SAFETY: owns a new unbound WinSock socket not aliased elsewhere.
    // AcceptEx will turn it into a connected stream before handing it off.
    Ok(unsafe{TcpStream::from_raw_socket(handle as std::os::windows::io::RawSocket)})
}

#[derive(Clone,Copy,Debug,PartialEq,Eq,Hash)]
pub struct AcceptToken(pub u64);

#[repr(C)]
struct AcceptContext{
    overlapped:UnsafeCell<OVERLAPPED>,
    listener:Arc<TcpListener>,
    accepted:Option<TcpStream>,
    // Zero first-receive bytes: do not delay accepting clients until they
    // send data. The two address blocks still need valid stable storage.
    addresses:Box<[UnsafeCell<u8>]>,
    token:AcceptToken,
}
impl AcceptContext{
    fn new(
        token:AcceptToken,listener:Arc<TcpListener>,accepted:TcpStream
    )->Box<Self>{
        Box::new(Self{
            overlapped:UnsafeCell::new(unsafe{mem::zeroed()}),
            listener,accepted:Some(accepted),
            addresses:(0..ACCEPT_BUFFER_BYTES).map(|_|UnsafeCell::new(0u8)).collect::<Vec<_>>().into_boxed_slice(),
            token,
        })
    }
    fn overlapped_ptr(&self)->*mut OVERLAPPED{self.overlapped.get()}
}
// Only moved under the acceptor State mutex. The OS writes through raw
// pointers into this pinned Box while it remains in the in-flight map.
unsafe impl Send for AcceptContext{}

/// The Host owns this socket and may either register it with the
/// full-duplex IocpWriter or wrap it in a version-pinned Actor message.
pub struct AcceptedConnection{
    pub token:AcceptToken,
    pub stream:TcpStream,
}
impl std::fmt::Debug for AcceptedConnection{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.debug_struct("AcceptedConnection")
            .field("token",&self.token)
            .field("local_addr",&self.stream.local_addr().ok())
            .field("peer_addr",&self.stream.peer_addr().ok())
            .finish()
    }
}
impl AcceptedConnection{
    pub fn peer_addr(&self)->io::Result<SocketAddr>{self.stream.peer_addr()}
    pub fn local_addr(&self)->io::Result<SocketAddr>{self.stream.local_addr()}
    /// Returns both the error and the SAME live socket on admission
    /// failure; callers can retry after connection capacity is freed.
    pub fn attach_to(
        self,transport:&IocpWriter
    )->Result<SocketId,(io::Error,AcceptedConnection)>{
        let Self{token,stream}=self;
        match transport.register_owned(stream){
            Ok(id)=>Ok(id),
            Err((error,stream))=>
                Err((error,AcceptedConnection{token,stream})),
        }
    }
}

pub struct AcceptOutcome{
    pub token:AcceptToken,
    pub result:io::Result<AcceptedConnection>,
}
pub struct AcceptDrainFailure{
    pub completed:Vec<AcceptOutcome>,
    pub error:io::Error,
}
impl std::fmt::Debug for AcceptDrainFailure{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.debug_struct("AcceptDrainFailure")
            .field("completed",&self.completed.len())
            .field("error",&self.error).finish()
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct AcceptStats{
    pub posted:usize,
    pub ready:usize,
    pub stopped:bool,
}

struct State{
    next:u64,
    stopped:bool,
    // A completed AcceptEx may be dequeued by another Host worker
    // while this mutex is locked; the pointer is removed only after
    // the OS reports its FINAL completion.
    inflight:HashMap<usize,Box<AcceptContext>>,
    pending:HashMap<AcceptToken,usize>,
    ready:VecDeque<AcceptOutcome>,
}

/// Dedicated IOCP listener; connection handoff is explicit and never
/// attempts to attach one socket to two different completion ports.
pub struct IocpAcceptor{
    port:HANDLE,
    listener:Arc<TcpListener>,
    accept_ex:AcceptExFn,
    state:Mutex<State>,
    ipv6:bool,
    capacity:usize,
}
unsafe impl Send for IocpAcceptor{}
unsafe impl Sync for IocpAcceptor{}
impl IocpAcceptor{
    pub fn bind(addr:SocketAddr,max_queued:usize)->io::Result<Self>{
        if max_queued==0{return Err(invalid());}
        let listener=Arc::new(TcpListener::bind(addr)?);
        let accept_ex=lookup_accept_ex(&listener)?;
        let port=unsafe{
            CreateIoCompletionPort(listener.as_raw_socket() as HANDLE,
                                   ptr::null_mut(),0,0)
        };
        if port.is_null(){return Err(io::Error::last_os_error());}
        Ok(Self{
            port,listener,accept_ex,ipv6:addr.is_ipv6(),capacity:max_queued,
            state:Mutex::new(State{
                next:1,stopped:false,inflight:HashMap::new(),
                pending:HashMap::new(),ready:VecDeque::new(),
            }),
        })
    }
    pub fn local_addr(&self)->io::Result<SocketAddr>{self.listener.local_addr()}
    pub fn stats(&self)->AcceptStats{
        let state=lock(&self.state);
        AcceptStats{
            posted:state.inflight.len(),ready:state.ready.len(),
            stopped:state.stopped,
        }
    }
    /// Pre-post a bounded zero-data AcceptEx request. Immediate success
    /// still receives an IOCP packet; never free OVERLAPPED here.
    pub fn post(&self)->io::Result<AcceptToken>{
        let mut state=lock(&self.state);
        if state.stopped{return Err(stopped());}
        if state.inflight.len()+state.ready.len()>=self.capacity{
            return Err(io::Error::new(io::ErrorKind::WouldBlock,
                                      "AcceptEx admission capacity"));
        }
        let token=AcceptToken(state.next);
        let next=state.next.checked_add(1).ok_or_else(invalid)?;
        let accepted=new_accept_socket(self.ipv6)?;
        let context=AcceptContext::new(token,Arc::clone(&self.listener),accepted);
        let pointer=context.overlapped_ptr() as usize;
        state.pending.insert(token,pointer);
        state.inflight.insert(pointer,context);
        let mut bytes=0u32;
        let submitted=unsafe{
            let ctx=state.inflight.get_mut(&pointer).expect("posted");
            (self.accept_ex)(
                ctx.listener.as_raw_socket() as usize,
                ctx.accepted.as_ref().expect("socket").as_raw_socket() as usize,
                ctx.addresses.as_ptr() as *mut c_void,
                0,ACCEPT_ADDR_BYTES,ACCEPT_ADDR_BYTES,
                &mut bytes,ctx.overlapped.get(),
            )
        };
        if submitted!=0{
            state.next=next;
            return Ok(token);
        }
        let error=unsafe{WSAGetLastError()};
        if error==IO_PENDING{
            state.next=next;
            return Ok(token);
        }
        state.pending.remove(&token);
        let removed=state.inflight.remove(&pointer);
        drop(state);
        // This AcceptEx was definitively rejected and has no OS-owned
        // context. Drop its unconnected socket outside the driver mutex.
        drop(removed);
        Err(io::Error::from_raw_os_error(error))
    }
    /// Best-effort replenishment for a dedicated Host accept loop.
    /// Keep up to target outstanding AcceptEx requests while respecting
    /// the stricter global (posted + ready) capacity bound. Concurrent
    /// callers may temporarily race toward target, but post() itself
    /// enforces the hard quota atomically under the State mutex.
    /// This never runs blocking or guest-owned callback code.
    pub fn replenish(&self,target:usize)->io::Result<usize>{
        if target==0{return Ok(0);}
        let target=target.min(self.capacity);
        let mut posted=0usize;
        loop{
            let state=self.stats();
            if state.stopped{return Err(stopped());}
            if state.posted>=target||
               state.posted+state.ready>=self.capacity{
                return Ok(posted);
            }
            match self.post(){
                Ok(_)=>posted+=1,
                Err(error) if error.kind()==io::ErrorKind::WouldBlock=>
                    return Ok(posted),
                Err(error)=>return Err(error),
            }
        }
    }
    /// Request cancellation; never complete just because CancelIoEx
    /// returned success. The final GQCS packet always owns retirement.
    pub fn cancel(&self,token:AcceptToken)->io::Result<()>{
        let state=lock(&self.state);
        let pointer=*state.pending.get(&token).ok_or_else(invalid)?;
        let ctx=state.inflight.get(&pointer).expect("pending context");
        let result=unsafe{
            CancelIoEx(ctx.listener.as_raw_socket() as HANDLE,
                       ctx.overlapped.get().cast_const())
        };
        if result==0{
            let error=unsafe{GetLastError()} as i32;
            // Not-found races with an already-dequeued completion.
            if error!=1168{return Err(io::Error::from_raw_os_error(error));}
        }
        Ok(())
    }
    /// One definitive kernel notification, including failed or canceled
    /// accepts. Keep returned connected sockets as owned Host results.
    /// A completion with non-null OVERLAPPED is a final notification
    /// even when GetQueuedCompletionStatus returns FALSE.
    pub fn poll_kernel(&self,timeout:Duration)->io::Result<bool>{
        let mut transferred=0u32;
        let mut key=0usize;
        let mut overlapped=ptr::null_mut();
        let millis=if timeout.is_zero(){0}else{
            timeout.as_millis().clamp(1,(u32::MAX-1) as u128) as u32
        };
        let status=unsafe{
            GetQueuedCompletionStatus(self.port,&mut transferred,
                                      &mut key,&mut overlapped,millis)
        };
        let error=if status==0{(unsafe{GetLastError()}) as i32}else{0};
        if overlapped.is_null(){
            return if error==WAIT_TIMEOUT{Ok(false)}
                   else{Err(io::Error::from_raw_os_error(error))};
        }
        let (context,failed_socket)={
            let mut state=lock(&self.state);
            let pointer=overlapped as usize;
            let mut context=state.inflight.remove(&pointer)
                .ok_or_else(||io::Error::other("unknown AcceptEx pointer"))?;
            state.pending.remove(&context.token);
            let token=context.token;
            // Keep the mutex through ready publication, so concurrent
            // post() cannot pass quota checks between removing inflight
            // and adding its completed connection to ready.
            let (outcome,failed_socket)=if status==0{
                (Err(io::Error::from_raw_os_error(
                    if error==CANCELLED{CANCELLED}else{error}
                )),None)
            }else{
                let stream=context.accepted.take().expect("completed accept");
                let listener_socket=context.listener.as_raw_socket() as usize;
                let updated=unsafe{
                    setsockopt(
                        stream.as_raw_socket() as usize,SOL_SOCKET,
                        SO_UPDATE_ACCEPT_CONTEXT,
                        &listener_socket as *const usize as *const u8,
                        size_of::<usize>() as i32,
                    )
                };
                if updated!=0{(Err(winsock_error()),Some(stream))}
                else{(Ok(AcceptedConnection{token,stream}),None)}
            };
            state.ready.push_back(AcceptOutcome{token,result:outcome});
            (context,failed_socket)
        };
        // All destructor work happens after leaving the listener mutex.
        drop(failed_socket);
        drop(context);
        Ok(true)
    }
    pub fn try_take_ready(&self)->Option<AcceptOutcome>{
        lock(&self.state).ready.pop_front()
    }
    /// Seal new submissions and request cancellation for ALL outstanding
    /// AcceptEx contexts. Does not discard already-accepted connections.
    pub fn stop(&self){
        let mut state=lock(&self.state);
        state.stopped=true;
        for context in state.inflight.values(){
            unsafe{
                let _=CancelIoEx(context.listener.as_raw_socket() as HANDLE,
                                 context.overlapped.get().cast_const());
            }
        }
    }
    /// Return all completed accepts plus whether the listener is fully
    /// drained. An OS error cannot silently drop accepted sockets.
    pub fn drain_until(
        &self,timeout:Duration
    )->Result<(Vec<AcceptOutcome>,bool),AcceptDrainFailure>{
        self.stop();
        let began=Instant::now();
        let mut collected=Vec::new();
        loop{
            while let Some(result)=self.try_take_ready(){collected.push(result);}
            if self.stats().posted==0{return Ok((collected,true));}
            let left=timeout.saturating_sub(began.elapsed());
            if left.is_zero(){return Ok((collected,false));}
            match self.poll_kernel(left){
                Ok(true)=>{},
                Ok(false)=>return Ok((collected,false)),
                Err(error)=>return Err(AcceptDrainFailure{
                    completed:collected,error,
                }),
            }
        }
    }
}
impl Drop for IocpAcceptor{
    fn drop(&mut self){
        self.stop();
        let state=self.state.get_mut().unwrap_or_else(|p|p.into_inner());
        // Fail closed if the owner abandoned undrained AcceptEx contexts.
        // A socket, its listener Arc, address buffer and OVERLAPPED must
        // survive until the kernel's final completion packet.
        for (_,context) in state.inflight.drain(){mem::forget(context);}
        unsafe{let _=CloseHandle(self.port);}
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    use std::io::Write;
    use std::net::{IpAddr,Ipv4Addr};
    use crate::windows_iocp::IoDirection;
    use crate::{IoResult};
    use cel_code_lifetime::CodeImage;
    use cel_lifecycle::{ResidencyRegistry,RetainReason};

    #[test]
    fn accept_ex_loopback_handoffs_to_full_duplex_iocp(){
        let bind=SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),0
        );
        let acceptor=IocpAcceptor::bind(bind,4).unwrap();
        let accept_token=acceptor.post().unwrap();
        let mut client=TcpStream::connect(acceptor.local_addr().unwrap()).unwrap();
        let mut ready=None;
        for _ in 0..30{
            acceptor.poll_kernel(Duration::from_millis(100)).unwrap();
            if let Some(result)=acceptor.try_take_ready(){
                ready=Some(result);break;
            }
        }
        let ready=ready.expect("AcceptEx completion missing");
        assert_eq!(ready.token,accept_token);
        let accepted=ready.result.unwrap();
        assert_eq!(accepted.token,accept_token);
        assert_eq!(accepted.peer_addr().unwrap().ip(),client.local_addr().unwrap().ip());
        let transport=IocpWriter::new(2).unwrap();
        let socket=accepted.attach_to(&transport).unwrap();
        let residency=ResidencyRegistry::new();
        let release=[191u8;32];
        residency.register(Arc::new(CodeImage::new(191,release,1,()))).unwrap();
        let recv=transport.recv(socket,32,
            residency.pin(release,RetainReason::NativeIo).unwrap()).unwrap();
        client.write_all(b"test").unwrap();
        let mut reply=None;
        for _ in 0..30{
            transport.poll_kernel(Duration::from_millis(100)).unwrap();
            if let Some(event)=transport.try_take_ready(){
                reply=Some(event);break;
            }
        }
        let reply=reply.expect("IOCP recv after AcceptEx not completed");
        assert_eq!(reply.token,recv);
        assert_eq!(reply.direction,IoDirection::Receive);
        let count=match reply.completion.outcome.result{
            IoResult::Bytes(n)=>n,_=>panic!("IOCP recv failed")
        };
        assert_eq!(reply.received.as_ref().unwrap().len(),count);
        drop(reply);
        assert!(residency.reclaim(release));
        assert_eq!(acceptor.stats().posted,0);
        assert_eq!(transport.pending_kernel(),0);
    }



    #[test]
    fn replenish_respects_posted_and_ready_socket_capacity(){
        let bind=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let acceptor=IocpAcceptor::bind(bind,2).unwrap();
        assert_eq!(acceptor.replenish(1).unwrap(),1);
        assert_eq!(acceptor.replenish(2).unwrap(),1);
        assert_eq!(acceptor.replenish(4).unwrap(),0);
        assert_eq!(acceptor.stats().posted,2);
        let client=TcpStream::connect(acceptor.local_addr().unwrap()).unwrap();
        let mut got_ready=false;
        for _ in 0..30{
            acceptor.poll_kernel(Duration::from_millis(100)).unwrap();
            if acceptor.stats().ready==1{got_ready=true;break;}
        }
        assert!(got_ready);
        assert_eq!(acceptor.stats().posted,1);
        assert_eq!(acceptor.replenish(2).unwrap(),0);
        let accepted=acceptor.try_take_ready().unwrap().result.unwrap();
        assert_eq!(accepted.peer_addr().unwrap().ip(),client.local_addr().unwrap().ip());
        drop(accepted);
        assert_eq!(acceptor.replenish(2).unwrap(),1);
        assert_eq!(acceptor.stats().posted,2);
        let (_results,drained)=acceptor.drain_until(Duration::from_secs(3)).unwrap();
        assert!(drained);
    }
    #[test]
    fn stopping_pending_accept_requires_final_kernel_packet(){
        let bind=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let acceptor=IocpAcceptor::bind(bind,1).unwrap();
        let token=acceptor.post().unwrap();
        acceptor.stop();
        assert!(acceptor.stats().stopped);
        assert!(acceptor.post().is_err());
        // A cancel request alone did not remove or free the native
        // OVERLAPPED context. Completion is the only release point.
        assert_eq!(acceptor.stats().posted,1);
        let (results,drained)=acceptor.drain_until(Duration::from_secs(3))
            .unwrap();
        assert!(drained);
        assert_eq!(results.len(),1);
        assert_eq!(results[0].token,token);
        assert!(results[0].result.is_err());
        assert_eq!(acceptor.stats().posted,0);
    }

    #[test]
    fn accepted_ready_socket_still_counts_against_total_quota(){
        let bind=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let acceptor=IocpAcceptor::bind(bind,1).unwrap();
        let first=acceptor.post().unwrap();
        let _client=TcpStream::connect(acceptor.local_addr().unwrap()).unwrap();
        let mut accepted=false;
        for _ in 0..30{
            acceptor.poll_kernel(Duration::from_millis(100)).unwrap();
            if acceptor.stats().ready==1{accepted=true;break;}
        }
        assert!(accepted);
        assert_eq!(acceptor.stats().posted,0);
        assert!(matches!(acceptor.post(),
            Err(e) if e.kind()==io::ErrorKind::WouldBlock));
        let finished=acceptor.try_take_ready().unwrap();
        assert_eq!(finished.token,first);
        assert!(finished.result.is_ok());
        drop(finished);
        // After consuming the ready entry, capacity is available again.
        let _second=acceptor.post().unwrap();
        let (_,drained)=acceptor.drain_until(Duration::from_secs(3)).unwrap();
        assert!(drained);
    }
    #[test]
    fn accept_ex_quota_and_shutdown_keep_owned_results(){
        let bind=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let acceptor=IocpAcceptor::bind(bind,1).unwrap();
        let token=acceptor.post().unwrap();
        assert_eq!(acceptor.stats().posted,1);
        assert!(matches!(acceptor.post(),Err(e) if e.kind()==io::ErrorKind::WouldBlock));
        let _client=TcpStream::connect(acceptor.local_addr().unwrap()).unwrap();
        let (collected,drained)=acceptor.drain_until(Duration::from_secs(3)).unwrap();
        assert!(drained);
        assert_eq!(collected.len(),1);
        assert_eq!(collected[0].token,token);
        assert_eq!(acceptor.stats().posted,0);
        assert!(acceptor.stats().stopped);
        assert!(acceptor.post().is_err());
    }
}
