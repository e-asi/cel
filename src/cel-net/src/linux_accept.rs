//! Linux epoll/accept4 TCP listener with bounded pending connections.
//!
//! A dedicated Host thread waits for listener readiness, accepts with
//! atomic SOCK_NONBLOCK|SOCK_CLOEXEC, and keeps fully owned TcpStreams
//! until the Host claims them. EPOLLONESHOT is rearmed only when the
//! pending queue has capacity, so slow Actor admission cannot create
//! an unbounded connection backlog in userspace.
#![cfg(target_os="linux")]
use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr,TcpListener,TcpStream};
use std::os::fd::{AsRawFd,FromRawFd,OwnedFd};
use std::ptr;
use std::sync::{Mutex,MutexGuard};
use std::time::Duration;
use crate::linux_epoll::{EpollInterest,EpollReactor,EpollToken};
use cel_lifecycle::ImagePin;

fn lock<T>(m:&Mutex<T>)->MutexGuard<'_,T>{
    m.lock().unwrap_or_else(|p|p.into_inner())
}
fn last_error()->io::Error{io::Error::last_os_error()}
fn invalid()->io::Error{
    io::Error::new(io::ErrorKind::InvalidInput,"invalid epoll acceptor quota")
}
pub struct AcceptedSocket{
    pub id:u64,
    pub stream:TcpStream,
    pub peer:SocketAddr,
}
impl std::fmt::Debug for AcceptedSocket{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        f.debug_struct("AcceptedSocket")
            .field("id",&self.id).field("peer",&self.peer).finish()
    }
}
impl AcceptedSocket{
    /// If the reactor is full, recover the SAME accepted socket for
    /// another attempt. A new native pin can be obtained for retries.
    pub fn attach(
        self,reactor:&EpollReactor,interest:EpollInterest,
        pin:Option<ImagePin>
    )->Result<EpollToken,(io::Error,AcceptedSocket)>{
        let Self{id,stream,peer}=self;
        match reactor.register_owned(stream,interest,pin){
            Ok(token)=>Ok(token),
            Err((error,stream))=>Err((error,AcceptedSocket{id,stream,peer})),
        }
    }
}
pub struct AcceptSnapshot{
    pub queued:usize,
    pub total_accepted:u64,
    pub paused_for_capacity:bool,
    pub stopped:bool,
}
struct State{
    next:u64,
    ready:VecDeque<AcceptedSocket>,
    armed:bool,
    stopped:bool,
}
pub struct EpollAcceptor{
    listener:TcpListener,
    fd:OwnedFd,
    state:Mutex<State>,
    capacity:usize,
    max_per_turn:usize,
}
impl EpollAcceptor{
    pub fn bind(
        addr:SocketAddr,max_ready:usize,max_per_turn:usize
    )->io::Result<Self>{
        if max_ready==0||max_per_turn==0||max_per_turn>1024{
            return Err(invalid());
        }
        let listener=TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let fd=unsafe{libc::epoll_create1(libc::EPOLL_CLOEXEC)};
        if fd<0{return Err(last_error());}
        // SAFETY: epoll_create1 returned a uniquely owned Linux fd.
        let fd=unsafe{OwnedFd::from_raw_fd(fd)};
        let mut event=libc::epoll_event{
            events:(libc::EPOLLIN|libc::EPOLLONESHOT) as u32,
            u64:1,
        };
        let registered=unsafe{
            libc::epoll_ctl(fd.as_raw_fd(),libc::EPOLL_CTL_ADD,
                listener.as_raw_fd(),&mut event)
        };
        if registered!=0{return Err(last_error());}
        Ok(Self{
            listener,fd,state:Mutex::new(State{
                next:1,ready:VecDeque::new(),armed:true,stopped:false,
            }),capacity:max_ready,max_per_turn,
        })
    }
    pub fn local_addr(&self)->io::Result<SocketAddr>{
        self.listener.local_addr()
    }
    pub fn snapshot(&self)->AcceptSnapshot{
        let state=lock(&self.state);
        AcceptSnapshot{
            queued:state.ready.len(),
            total_accepted:state.next-1,
            paused_for_capacity:state.ready.len()>=self.capacity,
            stopped:state.stopped,
        }
    }
    fn rearm(&self,state:&mut State)->io::Result<()>{
        if state.stopped||state.ready.len()>=self.capacity||state.armed{
            return Ok(());
        }
        let mut event=libc::epoll_event{
            events:(libc::EPOLLIN|libc::EPOLLONESHOT) as u32,
            u64:1,
        };
        let status=unsafe{
            libc::epoll_ctl(self.fd.as_raw_fd(),libc::EPOLL_CTL_MOD,
                self.listener.as_raw_fd(),&mut event)
        };
        if status!=0{return Err(last_error());}
        state.armed=true;
        Ok(())
    }
    /// Wait/accept on a dedicated Host thread only. The listener is
    /// nonblocking; each accept4 is bounded by the ready queue capacity
    /// AND max_per_turn so an aggressive peer cannot monopolize a turn.
    pub fn poll(&self,timeout:Duration)->io::Result<usize>{
        {
            let state=lock(&self.state);
            if state.stopped||state.ready.len()>=self.capacity{return Ok(0);}
        }
        let mut event=libc::epoll_event{events:0,u64:0};
        let millis=if timeout.is_zero(){0}else{timeout.as_millis().max(1).min(i32::MAX as u128) as i32};
        let n=unsafe{
            libc::epoll_wait(self.fd.as_raw_fd(),&mut event,1,millis)
        };
        if n<0{
            let e=last_error();
            if e.kind()==io::ErrorKind::Interrupted{return Ok(0);}
            return Err(e);
        }
        if n==0{return Ok(0);}
        // Only ONE Host accept poller should be used. Serialize actual
        // accept4 and queue publication under the admission mutex.
        let mut state=lock(&self.state);
        state.armed=false;
        let mut accepted=0;
        while !state.stopped&&state.ready.len()<self.capacity&&
              accepted<self.max_per_turn{
            let raw=unsafe{
                libc::accept4(
                    self.listener.as_raw_fd(),ptr::null_mut(),ptr::null_mut(),
                    libc::SOCK_NONBLOCK|libc::SOCK_CLOEXEC
                )
            };
            if raw<0{
                let error=last_error();
                match error.kind(){
                    io::ErrorKind::WouldBlock=>break,
                    io::ErrorKind::Interrupted=>continue,
                    _=>{
                        // Previously accepted streams stay owned by
                        // ready; never drop them on a later accept error.
                        let _=self.rearm(&mut state);
                        return Err(error);
                    }
                }
            }
            // SAFETY: accept4 returned a new distinct, owned socket FD.
            let stream=unsafe{TcpStream::from_raw_fd(raw)};
            let peer=match stream.peer_addr(){
                Ok(peer)=>peer,
                Err(error) if matches!(
                    error.kind(),
                    io::ErrorKind::NotConnected
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                )=>{
                    drop(stream);
                    continue;
                }
                Err(error)=>{
                    drop(stream);
                    let _=self.rearm(&mut state);
                    return Err(error);
                }
            };
            let id=state.next;
            state.next=match state.next.checked_add(1){
                Some(next)=>next,
                None=>{
                    drop(stream);
                    return Err(io::Error::other("accepted socket id overflow"));
                }
            };
            state.ready.push_back(AcceptedSocket{id,stream,peer});
            accepted+=1;
        }
        // Do not rearm while the userspace ready queue is full: allow
        // Host backpressure to propagate toward the kernel accept queue.
        self.rearm(&mut state)?;
        Ok(accepted)
    }
    /// Return one owned socket without dropping it, then rearm the
    /// listener when the ready queue has spare capacity again.
    pub fn take_ready(&self)->io::Result<Option<AcceptedSocket>>{
        let mut state=lock(&self.state);
        if state.ready.is_empty(){return Ok(None);}
        // Rearm before removing from the queue. A failed MOD keeps
        // the socket owned by the queue instead of losing it.
        if !state.stopped&&!state.armed{
            let mut event=libc::epoll_event{
                events:(libc::EPOLLIN|libc::EPOLLONESHOT) as u32,u64:1,
            };
            let status=unsafe{
                libc::epoll_ctl(self.fd.as_raw_fd(),libc::EPOLL_CTL_MOD,
                    self.listener.as_raw_fd(),&mut event)
            };
            if status!=0{return Err(last_error());}
            state.armed=true;
        }
        Ok(state.ready.pop_front())
    }
    pub fn stop(&self){
        let mut state=lock(&self.state);
        if state.stopped{return;}
        state.stopped=true;
        unsafe{
            let _=libc::epoll_ctl(self.fd.as_raw_fd(),libc::EPOLL_CTL_DEL,
                self.listener.as_raw_fd(),ptr::null_mut());
        }
        // Deliberately retain the already-accepted sockets in ready.
    }
    /// Drain all already accepted sockets to a Host owner, without
    /// inventing new connection events or dropping ready sockets.
    pub fn take_all(&self)->Vec<AcceptedSocket>{
        let mut state=lock(&self.state);
        state.ready.drain(..).collect()
    }
}
impl Drop for EpollAcceptor{
    fn drop(&mut self){self.stop();}
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::net::{IpAddr,Ipv4Addr};
    use cel_code_lifetime::CodeImage;
    use cel_lifecycle::{ResidencyRegistry,RetainReason};
    use std::sync::Arc;
    #[test]
    fn accept4_handoff_to_native_epoll_and_preserves_socket_on_capacity(){
        let address=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let listener=EpollAcceptor::bind(address,2,2).unwrap();
        let _client=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert_eq!(listener.poll(Duration::from_secs(2)).unwrap(),1);
        let socket=listener.take_ready().unwrap().unwrap();
        assert!(socket.id>0);
        let reactor=EpollReactor::new(1,8).unwrap();
        let registry=ResidencyRegistry::new();
        let id=[231u8;32];
        registry.register(Arc::new(CodeImage::new(231,id,1,()))).unwrap();
        let token=socket.attach(&reactor,EpollInterest::READ,
            Some(registry.pin(id,RetainReason::NativeIo).unwrap())).unwrap();
        assert_eq!(reactor.active(),1);
        let _second=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert_eq!(listener.poll(Duration::from_secs(2)).unwrap(),1);
        let socket=listener.take_ready().unwrap().unwrap();
        let failure=socket.attach(&reactor,EpollInterest::READ,None).unwrap_err();
        assert_eq!(failure.0.kind(),io::ErrorKind::WouldBlock);
        assert_eq!(failure.1.peer.ip(),listener.local_addr().unwrap().ip());
        reactor.unregister(token).unwrap();
        let replacement=failure.1.attach(&reactor,EpollInterest::READ,None).unwrap();
        reactor.unregister(replacement).unwrap();
        assert!(registry.reclaim(id));
    }
    #[test]
    fn accept_queue_capacity_pauses_until_host_reclaims_a_slot(){
        let address=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let listener=EpollAcceptor::bind(address,1,1).unwrap();
        let _first=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert_eq!(listener.poll(Duration::from_secs(2)).unwrap(),1);
        assert!(listener.snapshot().paused_for_capacity);
        let _second=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert_eq!(listener.poll(Duration::from_millis(0)).unwrap(),0);
        assert!(listener.take_ready().unwrap().is_some());
        assert!(!listener.snapshot().paused_for_capacity);
        assert_eq!(listener.poll(Duration::from_secs(2)).unwrap(),1);
        let ready=listener.take_all();
        assert_eq!(ready.len(),1);
        listener.stop();
        assert!(listener.snapshot().stopped);
    }
}
