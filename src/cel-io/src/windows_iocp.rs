//! Windows overlapped full-duplex TCP backend backed by a real IOCP.
//!
//! This is deliberately a low-level Host facility. Actor workers MUST NOT
//! block in poll_kernel(); a dedicated I/O completion thread owns that wait.
//! No pre-completion buffer, OVERLAPPED context or native CodeImage may
//! be destroyed on CancelIoEx or a shutdown request alone.

use std::cell::UnsafeCell;
use std::collections::{HashMap,HashSet};
use std::io;
use std::mem;
use std::net::TcpStream;
use std::os::windows::io::AsRawSocket;
use std::ptr;
use std::sync::{Arc,Mutex,MutexGuard};
use std::time::{Duration,Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle,GetLastError,HANDLE,INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Networking::WinSock::{
    WSASend,WSARecv,WSABUF,WSAGetLastError,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx,CreateIoCompletionPort,GetQueuedCompletionStatus,OVERLAPPED,
};
use crate::{
    Completion,ConfirmedCompletion,IoResult,KernelBuffer,OpError,OpToken,OperationStats,
    OperationTable,RetainReason,ImagePin,ShutdownPending,
};

const WSA_PENDING:i32=997;
const ERROR_OPERATION_ABORTED:i32=995;
const ERROR_NOT_FOUND:i32=1168;
const WAIT_TIMEOUT:i32=258;

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
    m.lock().unwrap_or_else(|p|p.into_inner())
}
fn invalid()->io::Error{
    io::Error::new(io::ErrorKind::InvalidInput,"invalid IOCP operation")
}
fn operation_error(error:OpError)->io::Error{
    io::Error::other(format!("native operation: {error:?}"))
}
fn sys_error()->io::Error{io::Error::last_os_error()}

#[derive(Copy,Clone,Debug,PartialEq,Eq,Hash)]
pub struct SocketId(pub u64);

/// OVERLAPPED is the FIRST field, so its stable pointer can be used
/// as a key in the process-private IOCP completion map.
/// WSABUF, a stable owned send or receive buffer, and the socket MUST
/// remain alive until GQCS dequeues the final completion packet.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum IoDirection{Send,Receive}

/// The pin is transferred to the message/handler rather than released
/// when the final native completion packet is dequeued.
pub struct IocpEvent{
    pub token:OpToken,
    pub direction:IoDirection,
    pub completion:ConfirmedCompletion,
    /// Available only for Receive; Bytes(0) signals TCP EOF.
    pub received:Option<Vec<u8>>,
}
impl IocpEvent{
    pub fn dispatch<R>(
        self,mapper:impl FnOnce(OpToken,IoDirection,Completion,Option<Vec<u8>>)->R
    )->Result<cel_lifecycle::PinnedResource<R>,OpError>{
        let Self{token,direction,completion,received}=self;
        completion.dispatch(move|outcome|mapper(token,direction,outcome,received))
    }
}
#[repr(C)]
struct IoContext{
    // The Windows kernel may mutate these two cells concurrently.
    // They must never be exposed via ordinary immutable Rust references.
    overlapped:UnsafeCell<OVERLAPPED>,
    flags:UnsafeCell<u32>,
    wsabuf:WSABUF,
    token:OpToken,
    socket_id:SocketId,
    direction:IoDirection,
    send_bytes:Option<KernelBuffer>,
    recv_bytes:Option<Box<[UnsafeCell<u8>]>>,
    socket:Arc<TcpStream>,
}
impl IoContext{
    fn new_send(
        token:OpToken,socket_id:SocketId,bytes:KernelBuffer,
        socket:Arc<TcpStream>
    )
    ->io::Result<Box<Self>>{
        let len=u32::try_from(bytes.len()).map_err(|_|invalid())?;
        let mut ctx=Box::new(Self{
            overlapped:UnsafeCell::new(unsafe{mem::zeroed()}),
            flags:UnsafeCell::new(0),
            wsabuf:WSABUF{len,buf:ptr::null_mut()},
            token,socket_id,direction:IoDirection::Send,
            send_bytes:Some(bytes),recv_bytes:None,socket
        });
        ctx.wsabuf.buf=ctx.send_bytes.as_ref().unwrap().as_ptr() as *mut u8;
        Ok(ctx)
    }
    fn new_receive(
        token:OpToken,socket_id:SocketId,capacity:usize,
        socket:Arc<TcpStream>
    )
    ->io::Result<Box<Self>>{
        let len=u32::try_from(capacity).map_err(|_|invalid())?;
        let mut ctx=Box::new(Self{
            overlapped:UnsafeCell::new(unsafe{mem::zeroed()}),
            flags:UnsafeCell::new(0),
            wsabuf:WSABUF{len,buf:ptr::null_mut()},
            token,socket_id,direction:IoDirection::Receive,
            send_bytes:None,
            recv_bytes:Some((0..capacity).map(|_|UnsafeCell::new(0u8)).collect::<Vec<_>>().into_boxed_slice()),
            socket
        });
        ctx.wsabuf.buf=ctx.recv_bytes.as_ref().unwrap().as_ptr() as *mut u8;
        Ok(ctx)
    }
    fn overlapped_ptr(&mut self)->*mut OVERLAPPED{self.overlapped.get()}
    /// Convert the completed owned receive buffer into a Vec in place.
    /// No borrowed kernel-writable alias can escape the final packet.
    fn take_received(&mut self,count:usize)->Option<Vec<u8>>{
        let raw=self.recv_bytes.take()?;
        let len=raw.len();
        let ptr=Box::into_raw(raw) as *mut u8;
        // SAFETY: `raw` was created from `Vec<UnsafeCell<u8>>::into_boxed_slice()` (len == cap),
        // `UnsafeCell<u8>` is `#[repr(transparent)]`, and the I/O operation has completed.
        let mut bytes=unsafe{Vec::from_raw_parts(ptr,len,len)};
        bytes.truncate(count.min(len));
        Some(bytes)
    }
}
// Native contexts move between Host threads ONLY under State's mutex.
// The OS sees raw stable pointers; no shared Rust references to the
// kernel-writable OVERLAPPED, flags or receive bytes are published.
unsafe impl Send for IoContext{}

struct State{
    next_socket:u64,
    closed:bool,
    sockets:HashMap<SocketId,Arc<TcpStream>>,
    // Indexed by the exact pinned OVERLAPPED pointer returned from GQCS.
    inflight:HashMap<usize,Box<IoContext>>,
    tokens:HashMap<OpToken,usize>,
    // TCP byte-stream correctness: exactly one pending send and one
    // pending receive per socket; multiple connections run concurrently.
    sending:HashSet<SocketId>,
    receiving:HashSet<SocketId>,
    // Recorded before the corresponding table acknowledgement is made
    // ready to consumers. Full-duplex results preserve receive bytes.
    finished:HashMap<OpToken,(IoDirection,Option<Vec<u8>>)>,
}

/// Real Windows IOCP socket writer. Each operation owns its own pinned
/// OVERLAPPED context; a single IOCP can service many registered sockets.
/// The Host should poll on a dedicated completion thread and use
/// OperationTable's wakeable acknowledged-completion queue for delivery.
pub struct IocpWriter{
    port:HANDLE,
    state:Mutex<State>,
    ops:Arc<OperationTable>,
    max_sockets:usize,
    max_send_bytes:usize,
    max_receive_bytes:usize,
}
/// New code can use this neutral name for the full-duplex engine;
/// IocpWriter is kept as a source compatibility alias for send users.
pub type IocpTransport=IocpWriter;
/// A transient IOCP wait error must not discard already delivered
/// completion capabilities. The Host still owns every pinned result
/// and can dispatch it before retrying the incomplete drain.
pub struct DrainFailure{
    pub completed:Vec<IocpEvent>,
    pub error:io::Error,
}
impl std::fmt::Debug for DrainFailure{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.debug_struct("DrainFailure")
            .field("completed_count",&self.completed.len())
            .field("error",&self.error).finish()
    }
}

// A Windows HANDLE is a process-local opaque value. Access to all
// mutable driver state is serialized by the Mutex; every SendContext
// lives at a stable heap address until the final IOCP packet.
unsafe impl Send for IocpWriter{}
unsafe impl Sync for IocpWriter{}

impl IocpWriter{
    pub fn new(max_inflight:usize)->io::Result<Self>{
        Self::new_with_limits(max_inflight,max_inflight,1024*1024)
    }
    /// Enforce independent socket, in-flight, and per-send byte quotas.
    /// At most max_inflight heap-stable OVERLAPPED contexts can be live.
    pub fn new_with_limits(
        max_inflight:usize,max_sockets:usize,max_send_bytes:usize
    )->io::Result<Self>{
        Self::new_with_io_limits(max_inflight,max_sockets,
                                 max_send_bytes,max_send_bytes)
    }
    /// Independent bounded receive and send allocations.
    pub fn new_with_io_limits(
        max_inflight:usize,max_sockets:usize,
        max_send_bytes:usize,max_receive_bytes:usize
    )->io::Result<Self>{
        if max_inflight==0||max_sockets==0||max_send_bytes==0||
           max_receive_bytes==0||
           max_send_bytes>u32::MAX as usize||
           max_receive_bytes>u32::MAX as usize{return Err(invalid());}
        // SAFETY: INVALID_HANDLE_VALUE with null existing port
        // creates a new, privately owned completion port.
        let port=unsafe{
            CreateIoCompletionPort(INVALID_HANDLE_VALUE,ptr::null_mut(),0,0)
        };
        if port.is_null(){return Err(sys_error());}
        Ok(Self{
            port,
            state:Mutex::new(State{
                next_socket:1,closed:false,
                sockets:HashMap::new(),inflight:HashMap::new(),
                tokens:HashMap::new(),finished:HashMap::new(),
                sending:HashSet::new(),receiving:HashSet::new(),
            }),
            ops:Arc::new(OperationTable::new(max_inflight)),
            max_sockets,max_send_bytes,max_receive_bytes,
        })
    }
    pub fn operations(&self)->Arc<OperationTable>{Arc::clone(&self.ops)}
    /// Compatibility entry point: on failed admission the caller-supplied
    /// socket is closed. Use register_owned for lossless AcceptEx handoff.
    pub fn register(&self,stream:TcpStream)->io::Result<SocketId>{
        self.register_owned(stream).map_err(|(error,_socket)|error)
    }
    /// Attach an AcceptEx-produced socket to this driver's IOCP port.
    /// On capacity, stopped driver or CreateIOCompletionPort failure,
    /// return the original socket so the AcceptEx Host can retry.
    pub fn register_owned(
        &self,stream:TcpStream
    )->Result<SocketId,(io::Error,TcpStream)>{
        let mut state=lock(&self.state);
        if state.closed{
            return Err((io::Error::other("IOCP transport stopped"),stream));
        }
        if state.sockets.len()>=self.max_sockets{
            return Err((io::Error::new(io::ErrorKind::WouldBlock,"IOCP socket capacity exhausted"),stream));
        }
        let id=SocketId(state.next_socket);
        let next=match state.next_socket.checked_add(1){
            Some(next)=>next,
            None=>return Err((io::Error::other("IOCP socket id exhausted"),stream)),
        };
        // This socket must not already be associated with a different
        // completion port; AcceptEx supplies a not-yet-associated one.
        let result=unsafe{
            CreateIoCompletionPort(stream.as_raw_socket() as HANDLE,self.port,
                                   id.0 as usize,0)
        };
        if result.is_null(){return Err((sys_error(),stream));}
        state.next_socket=next;
        state.sockets.insert(id,Arc::new(stream));
        Ok(id)
    }
    /// Remove admission to a socket. Inflight contexts still own a strong
    /// stream reference, so closes do not invalidate kernel accesses.
    pub fn unregister(&self,id:SocketId)->bool{
        let removed=lock(&self.state).sockets.remove(&id);
        let exists=removed.is_some();
        drop(removed); // outside IOCP state lock
        exists
    }
    /// Stop admission to one connection and request cancellation of its
    /// outstanding send/receive. Do not release any context until GQCS
    /// acknowledges the final packet for that exact OVERLAPPED pointer.
    /// Unlike unregister(), this also initiates cancel for in-flight I/O.
    pub fn close_socket(&self,id:SocketId)->bool{
        let removed={
            let mut state=lock(&self.state);
            let detached=state.sockets.remove(&id);
            if detached.is_some(){
                for ctx in state.inflight.values(){
                    if ctx.socket_id!=id{continue;}
                    let _=self.ops.cancel(ctx.token);
                    // CancelIoEx may race with a successful completion.
                    // Neither return value authorizes early frees.
                    unsafe{
                        let _=CancelIoEx(ctx.socket.as_raw_socket() as HANDLE,
                                         ctx.overlapped.get().cast_const());
                    }
                }
            }
            detached
        };
        let existed=removed.is_some();
        drop(removed); // guest/native drop glue never runs under State mutex
        existed
    }
    /// Issue one real WSASend. Immediate WSASend success is NOT a
    /// completion: Windows normally still enqueues an IOCP packet.
    /// The callback and CodeImage pins outlive that final notification.
    pub fn send(
        &self,socket:SocketId,bytes:Vec<u8>,pin:ImagePin
    )->io::Result<OpToken>{
        if pin.reason()!=RetainReason::NativeIo{
            return Err(operation_error(OpError::InvalidPinReason));
        }
        if bytes.len()>self.max_send_bytes{return Err(invalid());}
        let mut state=lock(&self.state);
        if state.closed{return Err(io::Error::other("IOCP writer stopped"));}
        let stream=Arc::clone(
            state.sockets.get(&socket).ok_or_else(invalid)?
        );
        if state.sending.contains(&socket){
            return Err(io::Error::new(io::ErrorKind::WouldBlock,
                "previous IOCP send on this socket is still in flight"));
        }
        let token=self.ops.begin_async_pinned(bytes,pin)
            .map_err(operation_error)?;
        if let Err(error)=self.ops.arm_async(token){
            drop(state);
            let _=self.ops.abort_unsubmitted(token,IoResult::Cancelled);
            return Err(operation_error(error));
        }
        let buffer=match self.ops.retain_kernel_buffer(token){
            Ok(buffer)=>buffer,
            Err(error)=>{
                drop(state);
                // Armed but definitely NOT submitted to the OS.
                let _=unsafe{
                    self.ops.submission_rejected(token,IoResult::Failed(-1))
                };
                return Err(operation_error(error));
            }
        };
        let mut context=match IoContext::new_send(token,socket,buffer,stream){
            Ok(context)=>context,
            Err(error)=>{
                // Still unsubmitted. No kernel reference exists, even
                // though the strict token was already armed.
                drop(state);
                let _=unsafe{
                    self.ops.submission_rejected(token,IoResult::Failed(-1))
                };
                return Err(error);
            }
        };
        let key=context.overlapped_ptr() as usize;
        // Register before calling the OS. Even if completion arrives
        // synchronously, the GQCS thread cannot remove this context
        // until we release the state lock after WSASend returns.
        state.tokens.insert(token,key);
        state.sending.insert(socket);
        state.inflight.insert(key,context);
        let sent=unsafe{
            let context=state.inflight.get_mut(&key).expect("inserted");
            let socket=context.socket.as_raw_socket() as usize;
            // Form two disjoint raw pointers without overlapping Rust
            // &mut borrows of this same pinned native context.
            let wsabuf=&mut context.wsabuf as *mut WSABUF;
            let overlapped=context.overlapped.get();
            WSASend(socket,wsabuf,1,ptr::null_mut(),0,overlapped,None)
        };
        if sent==0{return Ok(token);}
        let error=unsafe{WSAGetLastError()};
        if error==WSA_PENDING{return Ok(token);}
        // Synchronous failure guarantees there is no future IOCP
        // packet. Detach the native context under lock, then free
        // both the context and CodeImage pin AFTER unlocking.
        state.tokens.remove(&token);
        state.sending.remove(&socket);
        let rejected=state.inflight.remove(&key);
        drop(state);
        let _=unsafe{
            self.ops.submission_rejected(token,IoResult::Failed(error))
        };
        drop(rejected);
        Err(io::Error::from_raw_os_error(error))
    }
    /// Post a real overlapped WSARecv on an already-associated socket.
    /// Receive bytes are owned by ONE heap-stable, kernel-writable
    /// Box<[u8]>; the operation table only tracks the capacity and pin.
    /// Never expose that mutable native allocation before GQCS.
    pub fn recv(
        &self,socket:SocketId,capacity:usize,pin:ImagePin
    )->io::Result<OpToken>{
        if pin.reason()!=RetainReason::NativeIo{
            return Err(operation_error(OpError::InvalidPinReason));
        }
        if capacity==0||capacity>self.max_receive_bytes{return Err(invalid());}
        let mut state=lock(&self.state);
        if state.closed{return Err(io::Error::other("IOCP transport stopped"));}
        let stream=Arc::clone(state.sockets.get(&socket).ok_or_else(invalid)?);
        if state.receiving.contains(&socket){
            return Err(io::Error::new(io::ErrorKind::WouldBlock,
                "previous IOCP receive on this socket is still in flight"));
        }
        let token=self.ops.begin_async_receive_pinned(capacity,pin)
            .map_err(operation_error)?;
        if let Err(error)=self.ops.arm_async(token){
            drop(state);
            let _=self.ops.abort_unsubmitted(token,IoResult::Cancelled);
            return Err(operation_error(error));
        }
        let mut context=match IoContext::new_receive(token,socket,capacity,stream){
            Ok(context)=>context,
            Err(error)=>{
                // Not submitted yet: the OS holds NO native buffer.
                drop(state);
                let _=unsafe{
                    self.ops.submission_rejected(token,IoResult::Failed(-1))
                };
                return Err(error);
            }
        };
        let key=context.overlapped_ptr() as usize;
        state.tokens.insert(token,key);
        state.receiving.insert(socket);
        state.inflight.insert(key,context);
        // WSARecv flags are native IN/OUT storage in UnsafeCell.
        // Both WSABUF and OVERLAPPED live at stable Box addresses.
        let submitted=unsafe{
            let ctx=state.inflight.get_mut(&key).expect("inserted");
            let socket=ctx.socket.as_raw_socket() as usize;
            WSARecv(socket,&ctx.wsabuf,1,ptr::null_mut(),
                    ctx.flags.get(),ctx.overlapped.get(),None)
        };
        if submitted==0{return Ok(token);}
        let error=unsafe{WSAGetLastError()};
        if error==WSA_PENDING{return Ok(token);}
        state.tokens.remove(&token);
        state.receiving.remove(&socket);
        let rejected=state.inflight.remove(&key);
        drop(state);
        let _=unsafe{
            self.ops.submission_rejected(token,IoResult::Failed(error))
        };
        drop(rejected);
        Err(io::Error::from_raw_os_error(error))
    }
    /// CancelIoEx requests kernel cancellation and may lose a race with
    /// normal completion. Neither outcome permits freeing OVERLAPPED.
    pub fn cancel(&self,token:OpToken)->io::Result<bool>{
        let state=lock(&self.state);
        let key=*state.tokens.get(&token).ok_or_else(invalid)?;
        let ctx=state.inflight.get(&key).expect("owned context");
        let first=self.ops.cancel(token).map_err(operation_error)?;
        if first{
            // SAFETY: context remains pinned under state lock.
            let ok=unsafe{
                CancelIoEx(ctx.socket.as_raw_socket() as HANDLE,
                           ctx.overlapped.get().cast_const())
            };
            if ok==0{
                let error=unsafe{GetLastError()} as i32;
                // ERROR_NOT_FOUND: operation may have already completed.
                if error!=ERROR_NOT_FOUND{
                    return Err(io::Error::from_raw_os_error(error));
                }
            }
        }
        Ok(first)
    }
    /// Dequeue ONE definitive OS packet. The kernel no longer accesses
    /// this context. The operation table stages the result and wakes
    /// the Host even if an overlapping short buffer lease is still live.
    /// This method must only be called from dedicated I/O Host threads.
    pub fn poll_kernel(&self,timeout:Duration)->io::Result<bool>{
        let mut bytes=0u32;
        let mut completion_key=0usize;
        let mut overlapped=ptr::null_mut();
        let millis=if timeout.is_zero(){0}else{
            timeout.as_millis().clamp(1,(u32::MAX-1) as u128) as u32
        };
        let success=unsafe{
            GetQueuedCompletionStatus(self.port,&mut bytes,
                &mut completion_key,&mut overlapped,millis)
        };
        let error=if success==0{(unsafe{GetLastError()}) as i32}else{0};
        if overlapped.is_null(){
            return if error==WAIT_TIMEOUT{Ok(false)}
                else{Err(io::Error::from_raw_os_error(error))};
        }
        // Always locate the pointer in our OWN registry before any
        // dereference. Foreign or duplicate completions cannot free
        // an unrelated/possibly-reused native context.
        let result=if success!=0{IoResult::Bytes(bytes as usize)}
            else if error==ERROR_OPERATION_ABORTED{IoResult::Cancelled}
            else{IoResult::Failed(error)};
        // Serialize kernel acknowledgement against cancel and stop:
        // all three acquire State -> OperationTable in that order.
        let (context,recorded)={
            let mut state=lock(&self.state);
            let key=overlapped as usize;
            let mut ctx=state.inflight.remove(&key)
                .ok_or_else(||io::Error::other("unknown IOCP completion"))?;
            state.tokens.remove(&ctx.token);
            match ctx.direction{
                IoDirection::Send=>{state.sending.remove(&ctx.socket_id);},
                IoDirection::Receive=>{state.receiving.remove(&ctx.socket_id);},
            }
            let received=if ctx.direction==IoDirection::Receive{
                match result{
                    IoResult::Bytes(count)=>ctx.take_received(count),
                    _=>ctx.take_received(0),
                }
            }else{None};
            state.finished.insert(ctx.token,(ctx.direction,received));
            // SAFETY: GQCS returned the final packet for THIS exact
            // OVERLAPPED. Kernel access to ctx buffers is finished.
            let recorded=unsafe{self.ops.acknowledge_async(ctx.token,result)};
            if recorded.is_err(){state.finished.remove(&ctx.token);}
            (ctx,recorded)
        };
        // Release the native OVERLAPPED, socket and mutable buffer only
        // after actual OS completion, and OUTSIDE the State mutex.
        drop(context);
        recorded.map_err(operation_error)?;
        Ok(true)
    }
    /// Host management thread: collect already acknowledged completions.
    /// Returning the pinned result does not run guest callback code here.
    pub fn try_take_ready(&self)->Option<IocpEvent>{
        let (token,completion)=self.ops.try_take_ready_async()?;
        let (direction,received)=lock(&self.state).finished.remove(&token)
            .expect("kernel metadata published before acknowledgement");
        Some(IocpEvent{token,direction,completion,received})
    }
    pub fn stats(&self)->OperationStats{self.ops.stats()}
    pub fn pending_kernel(&self)->usize{lock(&self.state).inflight.len()}
    pub fn is_stopped(&self)->bool{lock(&self.state).closed}
    /// Cancel outstanding OS submissions, then drain the actual kernel
    /// packets and any deferred short buffer inspections. Completed
    /// values are returned, not dropped: callers must own their native
    /// callback pins until final response dispatch/destruction.
    ///
    /// The second return value is true ONLY after the operation table has
    /// zero outstanding tokens. false means the deadline expired: keep
    /// this IocpWriter alive and call drain_until again. Abandoning it
    /// triggers the documented fail-closed context retention.
    pub fn drain_until(
        &self,timeout:Duration
    )->Result<(Vec<IocpEvent>,bool),DrainFailure>{
        self.stop();
        let began=Instant::now();
        let mut completed=Vec::new();
        loop{
            while let Some(ready)=self.try_take_ready(){completed.push(ready);}
            if self.ops.active()==0&&self.pending_kernel()==0{
                return Ok((completed,true));
            }
            let left=timeout.saturating_sub(began.elapsed());
            if left.is_zero(){return Ok((completed,false));}
            if self.pending_kernel()!=0{
                match self.poll_kernel(left){
                    Ok(true)=>{},
                    Ok(false)=>return Ok((completed,false)),
                    Err(error)=>return Err(DrainFailure{completed,error}),
                }
            }else if self.ops.wait_for_ready_signal(left){
                continue;
            }else{return Ok((completed,false));}
        }
    }
    /// Seal submission; request cancellation of every outstanding send.
    /// Requires subsequent poll_kernel() until pending_kernel()==0
    /// and draining try_take_ready(). It does NOT close the IOCP handle
    /// or drop native buffers early.
    pub fn stop(&self)->ShutdownPending{
        let mut state=lock(&self.state);
        // Seal socket registration and submission under the SAME mutex
        // guarding active WSASend calls, then close OperationTable admission.
        state.closed=true;
        let pending=self.ops.shutdown();
        for ctx in state.inflight.values(){
            // CancelIoEx failure (including racing completion) does not
            // constitute an OS completion or authorize buffer free.
            unsafe{
                let _=CancelIoEx(ctx.socket.as_raw_socket() as HANDLE,
                                 ctx.overlapped.get().cast_const());
            }
        }
        drop(state);
        let _=self.ops.abort_prepared_after_shutdown();
        pending
    }
}
impl Drop for IocpWriter{
    fn drop(&mut self){
        self.stop();
        let state=self.state.get_mut().unwrap_or_else(|p|p.into_inner());
        // Fail closed on abandonment: an in-flight OVERLAPPED and its
        // socket must stay allocated until OS acknowledgement. A buggy
        // Host that drops this driver without draining deliberately
        // leaks only the still-inflight contexts; never risk UAF.
        for (_,context) in state.inflight.drain(){
            mem::forget(context);
        }
        // After any possible context retention, closing our own port
        // handle cannot free the heap-stable kernel buffers.
        unsafe{let _=CloseHandle(self.port);}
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
    fn loopback_overlapped_send_reaches_real_completion_port(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server,_)=listener.accept().unwrap();
        server.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let registry=ResidencyRegistry::new();
        let id=[170u8;32];
        registry.register(Arc::new(CodeImage::new(170,id,1,()))).unwrap();
        let writer=IocpWriter::new(8).unwrap();
        let socket=writer.register(client).unwrap();
        let token=writer.send(socket,b"cel-iocp".to_vec(),
            registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();

        let mut delivered=None;
        for _ in 0..30{
            let _=writer.poll_kernel(Duration::from_millis(100)).unwrap();
            if let Some(event)=writer.try_take_ready(){
                delivered=Some(event);break;
            }
        }
        let event=delivered.expect("IOCP never delivered packet");
        assert_eq!(event.token,token);
        assert_eq!(event.direction,IoDirection::Send);
        assert!(event.received.is_none());
        assert_eq!(event.completion.outcome.result,IoResult::Bytes(8));
        let mut data=[0u8;8];
        server.read_exact(&mut data).unwrap();
        assert_eq!(&data,b"cel-iocp");
        assert_eq!(registry.pins(id),Ok(1));
        drop(event);
        assert_eq!(registry.pins(id),Ok(0));
        assert!(registry.reclaim(id));
        assert_eq!(writer.pending_kernel(),0);
        assert_eq!(writer.stats().total,0);
        assert!(writer.unregister(socket));
    }


    #[test]
    fn iocp_limits_bound_registration_and_single_write(){
        assert!(IocpWriter::new_with_limits(0,1,32).is_err());
        assert!(IocpWriter::new_with_limits(1,0,32).is_err());
        assert!(IocpWriter::new_with_limits(1,1,0).is_err());
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let first=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer,_)=listener.accept().unwrap();
        let second=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer2,_)=listener.accept().unwrap();
        let writer=IocpWriter::new_with_limits(1,1,4).unwrap();
        let socket=writer.register(first).unwrap();
        assert!(writer.register(second).is_err());
        let registry=ResidencyRegistry::new();
        let id=[172u8;32];
        registry.register(Arc::new(CodeImage::new(172,id,1,()))).unwrap();
        assert!(writer.send(socket,vec![1,2,3,4,5],
            registry.pin(id,RetainReason::NativeIo).unwrap()).is_err());
        assert_eq!(writer.pending_kernel(),0);
        assert_eq!(registry.pins(id),Ok(0));
        assert!(registry.reclaim(id));
        assert!(writer.unregister(socket));
    }
    #[test]
    fn iocp_graceful_stop_drains_final_kernel_packets(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server,_)=listener.accept().unwrap();
        let registry=ResidencyRegistry::new();
        let id=[171u8;32];
        registry.register(Arc::new(CodeImage::new(171,id,1,()))).unwrap();
        let writer=IocpWriter::new(2).unwrap();
        let socket=writer.register(client).unwrap();
        let token=writer.send(socket,b"pending".to_vec(),
            registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let (all,drained)=writer.drain_until(Duration::from_secs(3)).unwrap();
        assert!(drained,"IOCP final packet was not drained");
        assert_eq!(all.len(),1);
        assert_eq!(all[0].token,token);
        assert_eq!(all[0].direction,IoDirection::Send);
        // Cancellation request may win or lose its race against send.
        assert!(matches!(all[0].completion.outcome.result,
            IoResult::Bytes(7)|IoResult::Cancelled|IoResult::Failed(_)));
        assert_eq!(writer.pending_kernel(),0);
        assert_eq!(writer.stats().total,0);
        assert_eq!(registry.pins(id),Ok(1));
        drop(all);
        assert!(registry.reclaim(id));
    }

    #[test]
    fn full_duplex_iocp_preserves_receive_bytes_and_send_ack_separately(){
        use std::io::Write;
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server,_)=listener.accept().unwrap();
        server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let residency=ResidencyRegistry::new();
        let id=[175u8;32];
        residency.register(Arc::new(CodeImage::new(175,id,1,()))).unwrap();
        let writer=IocpWriter::new_with_io_limits(4,1,1024,64).unwrap();
        let socket=writer.register(client).unwrap();
        let recv=writer.recv(socket,64,
            residency.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let send=writer.send(socket,b"cel-send".to_vec(),
            residency.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        server.write_all(b"hello").unwrap();
        let mut server_bytes=[0u8;8];
        server.read_exact(&mut server_bytes).unwrap();
        assert_eq!(&server_bytes,b"cel-send");
        let mut send_event=None;
        let mut recv_event=None;
        for _ in 0..40{
            writer.poll_kernel(Duration::from_millis(100)).unwrap();
            while let Some(event)=writer.try_take_ready(){
                match event.direction{
                    IoDirection::Send=>send_event=Some(event),
                    IoDirection::Receive=>recv_event=Some(event),
                }
            }
            if send_event.is_some()&&recv_event.is_some(){break;}
        }
        let sent=send_event.expect("send IOCP packet absent");
        assert_eq!(sent.token,send);
        assert_eq!(sent.completion.outcome.result,IoResult::Bytes(8));
        assert!(sent.received.is_none());
        let received=recv_event.expect("receive IOCP packet absent");
        assert_eq!(received.token,recv);
        let n=match received.completion.outcome.result{
            IoResult::Bytes(n)=>n,_=>panic!("unexpected recv result")
        };
        assert!(n>0&&n<=5);
        assert_eq!(received.received.as_deref(),Some(&b"hello"[..n]));
        assert_eq!(residency.pins(id),Ok(2));
        drop(sent);drop(received);
        assert_eq!(residency.pins(id),Ok(0));
        assert_eq!(writer.pending_kernel(),0);
        assert_eq!(writer.stats().total,0);
        assert!(residency.reclaim(id));
    }
    #[test]
    fn receive_zero_byte_completion_is_peer_fin_not_cancellation(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server,_)=listener.accept().unwrap();
        let residency=ResidencyRegistry::new();
        let id=[176u8;32];
        residency.register(Arc::new(CodeImage::new(176,id,1,()))).unwrap();
        let writer=IocpWriter::new_with_io_limits(2,1,64,64).unwrap();
        let socket=writer.register(client).unwrap();
        let token=writer.recv(socket,16,
            residency.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        drop(server);
        let mut ready=None;
        for _ in 0..30{
            writer.poll_kernel(Duration::from_millis(100)).unwrap();
            if let Some(event)=writer.try_take_ready(){ready=Some(event);break;}
        }
        let event=ready.expect("EOF completion missing");
        assert_eq!(event.token,token);
        assert_eq!(event.direction,IoDirection::Receive);
        assert_eq!(event.completion.outcome.result,IoResult::Bytes(0));
        assert_eq!(event.received.as_deref(),Some(&[][..]));
        drop(event);
        assert!(residency.reclaim(id));
    }
    #[test]
    fn receive_cancellation_requires_final_iocp_ack_before_unload(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server,_)=listener.accept().unwrap();
        let residency=ResidencyRegistry::new();
        let id=[177u8;32];
        residency.register(Arc::new(CodeImage::new(177,id,1,()))).unwrap();
        let writer=IocpWriter::new_with_io_limits(1,1,64,64).unwrap();
        let socket=writer.register(client).unwrap();
        let token=writer.recv(socket,16,
            residency.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        let _=writer.cancel(token).unwrap();
        assert!(residency.pins(id).unwrap()>0);
        assert!(!residency.reclaim(id));
        let (events,drained)=writer.drain_until(Duration::from_secs(3)).unwrap();
        assert!(drained);
        assert_eq!(events.len(),1);
        assert_eq!(events[0].token,token);
        assert_eq!(events[0].direction,IoDirection::Receive);
        assert!(matches!(events[0].completion.outcome.result,
            IoResult::Cancelled|IoResult::Failed(_)|IoResult::Bytes(_)));
        drop(events);
        assert!(residency.reclaim(id));
    }

    #[test]
    fn closing_socket_fences_admission_until_all_overlapped_ops_settle(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server,_)=listener.accept().unwrap();
        let registry=ResidencyRegistry::new();
        let image=[178u8;32];
        registry.register(Arc::new(CodeImage::new(178,image,1,()))).unwrap();
        let writer=IocpWriter::new_with_io_limits(2,1,64,64).unwrap();
        let socket=writer.register(client).unwrap();
        let token=writer.recv(socket,32,
            registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
        assert!(writer.close_socket(socket));
        assert!(!writer.close_socket(socket));
        assert!(writer.recv(socket,8,
            registry.pin(image,RetainReason::NativeIo).unwrap()).is_err());
        assert!(registry.pins(image).unwrap()>0);
        // The final kernel completion can still arrive after close.
        let (events,drained)=writer.drain_until(Duration::from_secs(3)).unwrap();
        assert!(drained);
        assert_eq!(events.len(),1);
        assert_eq!(events[0].token,token);
        assert_eq!(events[0].direction,IoDirection::Receive);
        drop(events);
        assert!(registry.reclaim(image));
    }
    #[test]
    fn duplicate_receive_admission_is_rejected_without_extra_pin_leak(){
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server,_)=listener.accept().unwrap();
        let registry=ResidencyRegistry::new();
        let image=[179u8;32];
        registry.register(Arc::new(CodeImage::new(179,image,1,()))).unwrap();
        let writer=IocpWriter::new_with_io_limits(3,1,64,64).unwrap();
        let socket=writer.register(client).unwrap();
        let first=writer.recv(socket,16,
            registry.pin(image,RetainReason::NativeIo).unwrap()).unwrap();
        let failure=writer.recv(socket,16,
            registry.pin(image,RetainReason::NativeIo).unwrap());
        assert!(matches!(failure,Err(ref e) if e.kind()==io::ErrorKind::WouldBlock));
        assert_eq!(writer.pending_kernel(),1);
        assert_eq!(registry.pins(image),Ok(1));
        assert!(writer.close_socket(socket));
        let (events,drained)=writer.drain_until(Duration::from_secs(3)).unwrap();
        assert!(drained);
        assert_eq!(events.len(),1);
        assert_eq!(events[0].token,first);
        drop(events);
        assert!(registry.reclaim(image));
    }
    #[test]
    fn iocp_stop_fences_new_socket_registration(){
        let writer=IocpWriter::new(2).unwrap();
        assert_eq!(writer.pending_kernel(),0);
        let snapshot=writer.stop();
        assert!(snapshot.armed.is_empty());
        assert!(writer.is_stopped());
        assert!(writer.operations().is_stopped());
        assert!(writer.stop().armed.is_empty());
    }
}
