//! Windows native AcceptEx -> full-duplex IOCP server admission pump.
//!
//! This is a dedicated HOST worker component, not an Actor scheduler task.
//! It keeps a bounded accept backlog, serializes handoff, and RETAINS an
//! accepted socket if the transport has no free capacity. No Guest-owned
//! callback is invoked under the listener or transport state locks.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use cel_io::windows_acceptex::{
    AcceptedConnection,AcceptOutcome,AcceptToken,IocpAcceptor,
};
use cel_io::windows_iocp::{IocpWriter,SocketId};

#[derive(Debug)]
pub enum PumpEvent{
    Idle,
    Attached{token:AcceptToken,socket:SocketId},
    /// No connection can be lost: the original TcpStream remains in the
    /// pump's blocked slot until capacity is freed or the Host takes it.
    Backpressured{error:io::Error},
    AcceptFailed{token:AcceptToken,error:io::Error},
}
pub struct IocpServerPump{
    acceptor:IocpAcceptor,
    transport:IocpWriter,
    target_pending:usize,
    blocked:Option<AcceptedConnection>,
}
impl IocpServerPump{
    pub fn bind(
        address:SocketAddr,max_pending_accepts:usize,max_connections:usize,
        max_operations:usize,max_send_bytes:usize,max_receive_bytes:usize,
    )->io::Result<Self>{
        if max_pending_accepts==0||max_connections==0{
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,"zero server admission quota"
            ));
        }
        let acceptor=IocpAcceptor::bind(address,max_pending_accepts)?;
        let transport=IocpWriter::new_with_io_limits(
            max_operations,max_connections,max_send_bytes,max_receive_bytes
        )?;
        let target_pending=max_pending_accepts.min(max_connections);
        let pump=Self{acceptor,transport,target_pending,blocked:None};
        pump.acceptor.replenish(target_pending)?;
        Ok(pump)
    }
    pub fn local_addr(&self)->io::Result<SocketAddr>{
        self.acceptor.local_addr()
    }
    pub fn transport(&self)->&IocpWriter{&self.transport}
    pub fn acceptor(&self)->&IocpAcceptor{&self.acceptor}
    pub fn has_blocked_connection(&self)->bool{self.blocked.is_some()}
    /// Transfer a backpressured accepted socket to a supervisor instead
    /// of having the pump retry it. The Host now owns its final fate.
    pub fn take_blocked(&mut self)->Option<AcceptedConnection>{
        self.blocked.take()
    }
    fn attach(&mut self,accepted:AcceptedConnection)->PumpEvent{
        let token=accepted.token;
        match accepted.attach_to(&self.transport){
            Ok(socket)=>PumpEvent::Attached{token,socket},
            Err((error,accepted))=>{
                if error.kind()==io::ErrorKind::WouldBlock{
                    debug_assert!(self.blocked.is_none());
                    self.blocked=Some(accepted);
                }
                PumpEvent::Backpressured{error}
            }
        }
    }
    /// One bounded Host admission iteration. When a connection has
    /// failed IOCP handoff, retry it FIRST; do not accept more until
    /// the old socket's ownership has been resolved.
    pub fn poll_once(&mut self,timeout:Duration)->io::Result<PumpEvent>{
        if let Some(accepted)=self.blocked.take(){
            return Ok(self.attach(accepted));
        }
        self.acceptor.replenish(self.target_pending)?;
        if let Some(outcome)=self.acceptor.try_take_ready(){
            return Ok(self.handle(outcome));
        }
        if !self.acceptor.poll_kernel(timeout)?{
            return Ok(PumpEvent::Idle);
        }
        match self.acceptor.try_take_ready(){
            Some(outcome)=>Ok(self.handle(outcome)),
            None=>Ok(PumpEvent::Idle),
        }
    }
    fn handle(&mut self,outcome:AcceptOutcome)->PumpEvent{
        match outcome{
            AcceptOutcome{result:Ok(accepted),..}=>self.attach(accepted),
            AcceptOutcome{token,result:Err(error)}=>
                PumpEvent::AcceptFailed{token,error},
        }
    }
    /// Seal both backends. A Host must subsequently call their
    /// drain_until() methods until true; a cancel REQUEST alone is
    /// insufficient evidence to release any OVERLAPPED context.
    pub fn stop(&self){
        self.acceptor.stop();
        self.transport.stop();
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use std::io::Write;
    use std::net::{IpAddr,Ipv4Addr,TcpStream};
    use std::time::Duration;
    use cel_code_lifetime::CodeImage;
    use cel_lifecycle::{ResidencyRegistry,RetainReason};
    use cel_io::windows_iocp::IoDirection;

    fn bind()->IocpServerPump{
        let address=SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST),0);
        IocpServerPump::bind(address,2,1,2,128,128).unwrap()
    }
    #[test]
    fn native_acceptex_pump_handoffs_to_iocp_recv(){
        let mut pump=bind();
        let mut client=TcpStream::connect(pump.local_addr().unwrap()).unwrap();
        let mut attached=None;
        for _ in 0..30{
            match pump.poll_once(Duration::from_millis(100)).unwrap(){
                PumpEvent::Attached{token,socket}=>{
                    attached=Some((token,socket));break;
                },
                PumpEvent::Idle=>{},
                event=>panic!("unexpected accept event: {event:?}"),
            }
        }
        let (token,socket)=attached.expect("accept was not delivered");
        assert!(token.0>0);
        let registry=ResidencyRegistry::new();
        let id=[211u8;32];
        registry.register(std::sync::Arc::new(
            CodeImage::new(211,id,1,())
        )).unwrap();
        let recv=pump.transport().recv(socket,128,
            registry.pin(id,RetainReason::NativeIo).unwrap()).unwrap();
        client.write_all(b"hello").unwrap();
        let mut got=None;
        for _ in 0..30{
            pump.transport().poll_kernel(Duration::from_millis(100)).unwrap();
            if let Some(event)=pump.transport().try_take_ready(){
                got=Some(event);break;
            }
        }
        let event=got.expect("IOCP did not receive after AcceptEx handoff");
        assert_eq!(event.direction,IoDirection::Receive);
        assert_eq!(event.token,recv);
        assert_eq!(event.received.as_deref(),Some(&b"hello"[..]));
        drop(event);
        assert!(registry.reclaim(id));
        pump.stop();
        let (_accepts,accept_drained)=pump.acceptor()
            .drain_until(Duration::from_secs(3)).unwrap();
        assert!(accept_drained);
        let (_writes,io_drained)=pump.transport()
            .drain_until(Duration::from_secs(3)).unwrap();
        assert!(io_drained);
    }
    #[test]
    fn blocked_handoff_retries_original_socket_after_capacity_frees(){
        let mut pump=bind();
        let _first=TcpStream::connect(pump.local_addr().unwrap()).unwrap();
        let mut first_socket=None;
        for _ in 0..30{
            match pump.poll_once(Duration::from_millis(100)).unwrap(){
                PumpEvent::Attached{socket,..}=>{
                    first_socket=Some(socket);break;
                },
                PumpEvent::Idle=>{},
                event=>panic!("unexpected first accept: {event:?}"),
            }
        }
        let first_socket=first_socket.expect("first accept missing");
        // Writer can hold only one registered TCP connection.
        let _second=TcpStream::connect(pump.local_addr().unwrap()).unwrap();
        let mut blocked=false;
        for _ in 0..30{
            match pump.poll_once(Duration::from_millis(100)).unwrap(){
                PumpEvent::Backpressured{..}=>{blocked=true;break;},
                PumpEvent::Idle=>{},
                event=>panic!("unexpected second accept: {event:?}"),
            }
        }
        assert!(blocked);
        assert!(pump.has_blocked_connection());
        assert!(pump.transport().unregister(first_socket));
        let replacement=pump.poll_once(Duration::from_millis(100)).unwrap();
        assert!(matches!(replacement,PumpEvent::Attached{..}));
        assert!(!pump.has_blocked_connection());
    }
}
