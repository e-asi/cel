//! Native Linux accept4 + epoll full-duplex Host TCP server pump.
//!
//! Entry points run on dedicated Host I/O workers, never on the
//! user Actor scheduler. The Host explicitly decides when to forward
//! owned received data into a bounded version-pinned Actor mailbox.
#![cfg(target_os="linux")]

use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use cel_lifecycle::ImagePin;
use crate::linux_accept::{AcceptedSocket,EpollAcceptor};
use crate::linux_epoll::{EpollInterest,EpollReactor,EpollToken};
use crate::linux_stream::{
    EpollIoDriver,EpollIoTurn,EpollWriteQueue,QueueStats,
    ScheduleWriteError,
};

pub enum ServerAccept{
    Idle,
    Attached{accept_id:u64,token:EpollToken,peer:SocketAddr},
    Backpressured{error:io::Error},
}
impl std::fmt::Debug for ServerAccept{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        match self{
            Self::Idle=>f.write_str("Idle"),
            Self::Attached{accept_id,token,peer}=>f.debug_struct("Attached")
                .field("accept_id",accept_id).field("token",token)
                .field("peer",peer).finish(),
            Self::Backpressured{error}=>f.debug_struct("Backpressured")
                .field("error",error).finish(),
        }
    }
}
pub struct LinuxServerPump{
    acceptor:EpollAcceptor,
    reactor:EpollReactor,
    writes:EpollWriteQueue,
    io:EpollIoDriver,
    blocked:Option<AcceptedSocket>,
}
impl LinuxServerPump{
    pub fn bind(
        addr:SocketAddr,max_connections:usize,max_pending_accepts:usize,
        max_events:usize,global_write_budget:usize,
        per_connection_write_budget:usize,max_message:usize,
        read_turn_budget:usize,write_turn_budget:usize
    )->io::Result<Self>{
        let acceptor=EpollAcceptor::bind(addr,max_pending_accepts,64)?;
        let reactor=EpollReactor::new(max_connections,max_events)?;
        let writes=EpollWriteQueue::new(
            global_write_budget,per_connection_write_budget,
            max_message,write_turn_budget
        )?;
        let io=EpollIoDriver::new(read_turn_budget,
                                   read_turn_budget.min(8192))?;
        Ok(Self{acceptor,reactor,writes,io,blocked:None})
    }
    pub fn local_addr(&self)->io::Result<SocketAddr>{
        self.acceptor.local_addr()
    }
    pub fn active(&self)->usize{self.reactor.active()}
    pub fn write_stats(&self)->QueueStats{self.writes.stats()}
    pub fn has_blocked_socket(&self)->bool{self.blocked.is_some()}
    pub fn take_blocked(&mut self)->Option<AcceptedSocket>{
        self.blocked.take()
    }
    /// On missing available transport capacity, keep the accepted TCP
    /// socket owned in blocked. The next turn retries this SAME socket
    /// with a fresh native pin before considering another accept.
    pub fn accept_one(
        &mut self,timeout:Duration,pin:Option<ImagePin>
    )->io::Result<ServerAccept>{
        if let Some(accepted)=self.blocked.take(){
            return Ok(self.attach(accepted,pin));
        }
        if let Some(accepted)=self.acceptor.take_ready()?{
            return Ok(self.attach(accepted,pin));
        }
        if self.acceptor.poll(timeout)?==0{return Ok(ServerAccept::Idle);}
        match self.acceptor.take_ready()?{
            Some(accepted)=>Ok(self.attach(accepted,pin)),
            None=>Ok(ServerAccept::Idle),
        }
    }
    fn attach(&mut self,accepted:AcceptedSocket,pin:Option<ImagePin>)
    ->ServerAccept{
        let id=accepted.id;
        let peer=accepted.peer;
        match accepted.attach(&self.reactor,EpollInterest::READ,pin){
            Ok(token)=>ServerAccept::Attached{accept_id:id,token,peer},
            Err((error,accepted))=>{
                if error.kind()==io::ErrorKind::WouldBlock{
                    self.blocked=Some(accepted);
                }
                ServerAccept::Backpressured{error}
            }
        }
    }
    /// A short bounded packet-processing turn, not a background task.
    /// All returned EpollIoTurn objects retain independent CodeImage
    /// callback pins until Guest/Actor dispatch and Drop complete.
    pub fn poll_io(&self,timeout:Duration)->io::Result<Vec<EpollIoTurn>>{
        self.io.poll_turns(&self.reactor,&self.writes,timeout)
    }
    pub fn send(
        &self,token:EpollToken,bytes:Vec<u8>,pin:Option<ImagePin>
    )->Result<(),ScheduleWriteError>{
        self.writes.enqueue_and_rearm(&self.reactor,token,bytes,pin)
    }
    /// Remove connection and refund all queued native write memory.
    /// Its queued ImagePins and socket Arc are destroyed outside the
    /// internal Mutex guards; previously emitted Actor events survive.
    pub fn close(&self,token:EpollToken)->io::Result<()>{
        self.reactor.unregister(token)?;
        self.writes.cancel(token);
        Ok(())
    }
    /// Stop both native listeners and streams. Return accepted sockets
    /// that never became registered so Host may account for every
    /// connection rather than losing them silently during shutdown.
    pub fn stop(&mut self)->Vec<AcceptedSocket>{
        self.acceptor.stop();
        self.writes.shutdown();
        self.reactor.shutdown();
        let mut pending=self.acceptor.take_all();
        if let Some(blocked)=self.blocked.take(){pending.push(blocked);}
        pending
    }
}
#[cfg(test)]
mod tests{
    use super::*;
    use std::net::{IpAddr,Ipv4Addr,TcpStream};
    use std::io::{Read,Write};
    use cel_code_lifetime::CodeImage;
    use cel_lifecycle::{ResidencyRegistry,RetainReason};
    use std::sync::Arc;
    #[test]
    fn native_linux_accept_and_epoll_read_write_one_connection(){
        let addr=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let mut server=LinuxServerPump::bind(
            addr,2,2,32,512,256,128,64,64
        ).unwrap();
        let mut client=TcpStream::connect(server.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let residency=ResidencyRegistry::new();
        let id=[241u8;32];
        residency.register(Arc::new(CodeImage::new(241,id,1,()))).unwrap();
        let mut attached=None;
        for _ in 0..30{
            match server.accept_one(Duration::from_millis(100),
                Some(residency.pin(id,RetainReason::NativeIo).unwrap())
            ).unwrap(){
                ServerAccept::Attached{token,..}=>{attached=Some(token);break;}
                ServerAccept::Idle=>{},
                ServerAccept::Backpressured{error}=>panic!("{error}"),
            }
        }
        let token=attached.expect("accept4 never returned a connection");
        client.write_all(b"hello").unwrap();
        let mut read=None;
        for _ in 0..30{
            for turn in server.poll_io(Duration::from_millis(100)).unwrap(){
                if !turn.read.received.is_empty(){read=Some(turn);break;}
            }
            if read.is_some(){break;}
        }
        let turn=read.expect("epoll never received client bytes");
        assert_eq!(turn.token(),token);
        assert_eq!(turn.read.received,b"hello");
        assert_eq!(turn.image_version(),Some(241));
        let message=turn.dispatch(move|_,_,_,_,read,_,_|read.received).unwrap();
        assert_eq!(message.get().as_slice(),b"hello");
        server.send(token,b"world".to_vec(),
            Some(residency.pin(id,RetainReason::NativeIo).unwrap())
        ).unwrap();
        for _ in 0..30{
            let _=server.poll_io(Duration::from_millis(100)).unwrap();
            if server.write_stats().pending_bytes==0{break;}
        }
        let mut received=[0u8;5];
        client.read_exact(&mut received).unwrap();
        assert_eq!(&received,b"world");
        server.close(token).unwrap();
        assert!(!residency.reclaim(id));
        drop(message);
        assert!(residency.reclaim(id));
        assert!(server.stop().is_empty());
    }
    #[test]
    fn native_linux_capacity_retry_owns_the_same_accepted_socket(){
        let addr=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        let mut server=LinuxServerPump::bind(
            addr,1,2,8,64,32,32,8,8
        ).unwrap();
        let _first=TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let mut first_token=None;
        for _ in 0..30{
            match server.accept_one(Duration::from_millis(100),None).unwrap(){
                ServerAccept::Attached{token,..}=>{
                    first_token=Some(token);break;
                }
                ServerAccept::Idle=>{},
                ServerAccept::Backpressured{..}=>panic!("first capacity"),
            }
        }
        let first=first_token.expect("no first client");
        let _second=TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let mut blocked=false;
        for _ in 0..30{
            match server.accept_one(Duration::from_millis(100),None).unwrap(){
                ServerAccept::Backpressured{..}=>{blocked=true;break;}
                ServerAccept::Idle=>{},
                ServerAccept::Attached{..}=>panic!("admitted above capacity"),
            }
        }
        assert!(blocked);
        assert!(server.has_blocked_socket());
        server.close(first).unwrap();
        assert!(matches!(
            server.accept_one(Duration::from_millis(100),None).unwrap(),
            ServerAccept::Attached{..}
        ));
        assert!(!server.has_blocked_socket());
        server.stop();
    }
}
