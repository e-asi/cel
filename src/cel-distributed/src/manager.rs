//! Explicit node driving on a dedicated administrative thread.
//!
//! No background threads, automatic retries, heartbeat or event queues are
//! created. Every operation returns its lifecycle events even when it fails.
//! Consume each report before making the next call. In particular, process
//! NodeUp before receiving messages and call `shutdown` to observe NodeDown
//! for every remaining session. Drop only releases resources; it cannot
//! deliver events to an application which has abandoned the manager.
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::sync::Arc;
use std::time::{Duration, Instant};
use crate::cookie::Cookie;
use crate::discovery::{DiscoveryClient, DiscoveryEntry, Registration};
use crate::mailbox::{RejectedMessage, RemoteMailboxRouter};
use crate::node::{DownReason, NodeConfig, NodeConnection, NodeError, NodeEvent, NodeIdentity, NodeName, NodeVisibility};
use crate::transport::{PeerConnection, PeerOptions, RejectReason, SendReceipt, TransportError, TransportPolicy};
use crate::{Message, RemoteActor};


#[derive(Clone, Debug)]
pub struct ManagerConfig {
    pub node: NodeConfig,
    /// Port zero selects an available distribution port.
    pub listen: SocketAddr,
    /// Address published through the local registry. Port zero inherits the
    /// actual bound port. Required when listening on a wildcard address.
    pub advertise: Option<SocketAddr>,
    pub transport: PeerOptions,
    pub max_peers: usize,
    pub export_capacity: usize,
    pub connect_timeout: Duration,
    pub accept_timeout: Duration,
}
impl ManagerConfig {
    /// An explicit opt-in to unauthenticated, same-host development sessions.
    pub fn local_dev(identity: NodeIdentity) -> Result<Self, Error> {
        Ok(Self {
            node: NodeConfig::new(identity)?,
            listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            advertise: None,
            transport: PeerOptions { policy: TransportPolicy::LocalDev, ..PeerOptions::default() },
            max_peers: 4096,
            export_capacity: 65_536,
            connect_timeout: Duration::from_secs(5),
            accept_timeout: Duration::from_secs(5),
        })
    }
    /// Shared-secret admission for peers that may not share this host.
    ///
    /// The cookie authorises the session and keys frame integrity. Traffic is
    /// still plaintext. Trusted networks may use it directly; deployments
    /// requiring confidentiality need a separate TLS transport.
    pub fn shared_secret(identity: NodeIdentity, cookie: Cookie, listen: SocketAddr) -> Result<Self, Error> {
        Ok(Self {
            node: NodeConfig::new(identity)?,
            listen,
            advertise: None,
            transport: PeerOptions {
                policy: TransportPolicy::Cookie,
                cookie: Some(cookie),
                ..PeerOptions::default()
            },
            max_peers: 4096,
            export_capacity: 65_536,
            connect_timeout: Duration::from_secs(5),
            accept_timeout: Duration::from_secs(5),
        })
    }
    fn validate(&self) -> Result<(), Error> {
        self.node.validate()?;
        crate::discovery::validate_endpoint(self.listen, true, true)?;
        if let Some(address) = self.advertise {
            crate::discovery::validate_endpoint(address, false, true)?;
            if address.is_ipv4() != self.listen.is_ipv4() {
                return Err(Error::InvalidConfig("advertise and listen address families must agree"));
            }
        } else if self.listen.ip().is_unspecified() {
            return Err(Error::InvalidConfig("wildcard listener requires an explicit advertise address"));
        }
        // A cookie session may bind a routable address because every peer must
        // prove the secret; LocalDev stays same-host because it has no
        // admission at all.
        let requires_cookie = self.transport.policy == TransportPolicy::Cookie;
        if !requires_cookie && !self.listen.ip().is_loopback() {
            return Err(Error::InvalidConfig(
                "manager listener must be loopback unless cookies are required",
            ));
        }
        if !requires_cookie && self.advertise.is_some_and(|address| !address.ip().is_loopback()) {
            return Err(Error::InvalidConfig("non-loopback advertisement requires cookie admission"));
        }
        if requires_cookie && self.transport.cookie.is_none() {
            return Err(Error::InvalidConfig("cookie policy requires a shared secret"));
        }
        if let SocketAddr::V6(address) = self.listen {
            if address.scope_id() != 0 || address.flowinfo() != 0 {
                return Err(Error::InvalidConfig("IPv6 scope and flow information must be zero"));
            }
        }
        if !matches!(self.transport.policy, TransportPolicy::LocalDev | TransportPolicy::Cookie) {
            return Err(Error::InvalidConfig(
                "manager requires explicit LocalDev or Cookie policy",
            ));
        }
        if self.transport.visibility != self.node.visibility {
            return Err(Error::InvalidConfig("node and transport visibility must agree"));
        }
        if self.node.connect_all {
            return Err(Error::InvalidConfig("automatic connection propagation is not implemented"));
        }
        if self.max_peers == 0 || self.export_capacity == 0 {
            return Err(Error::InvalidConfig("peer or export capacity exceeds manager bounds"));
        }
        self.transport.limits.validate().map_err(|reason| Error::Transport(TransportError::Rejected(reason)))?;
        for timeout in [self.connect_timeout, self.accept_timeout, self.transport.hello_timeout,
            self.transport.read_timeout, self.transport.write_timeout]
        {
            if timeout.is_zero() {
                return Err(Error::InvalidConfig("timeouts must be positive"));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum Error {
    InvalidConfig(&'static str), Closed, Capacity, SelfConnection,
    PeerNotFound, AlreadyConnected, IdentityInUse, NotConnected, StaleSession, DataPlaneOwned,
    Discovery(crate::discovery::Error), Node(NodeError), Transport(TransportError),
    Mailbox(crate::mailbox::Error), Io(io::Error),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "node manager: {self:?}") }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Discovery(error) => Some(error), Self::Node(error) => Some(error),
            Self::Transport(error) => Some(error), Self::Io(error) => Some(error), _ => None,
        }
    }
}
impl From<NodeError> for Error { fn from(error: NodeError) -> Self { Self::Node(error) } }
impl From<io::Error> for Error { fn from(error: io::Error) -> Self { Self::Io(error) } }
impl From<TransportError> for Error { fn from(error: TransportError) -> Self { Self::Transport(error) } }
impl From<crate::discovery::Error> for Error {
    fn from(error: crate::discovery::Error) -> Self { Self::Discovery(error) }
}

/// Events are never hidden inside an error or a finite queue which can fill.
/// A normal operation returns at most one lifecycle event; shutdown returns
/// at most `max_peers`. Process these events before the next driver call.
#[must_use = "process lifecycle events even when the operation failed"]
#[derive(Debug)]
pub struct DriverReport<T, E = Error> {
    pub outcome: Result<T, E>,
    pub events: Vec<NodeEvent>,
}
impl<T, E> DriverReport<T, E> {
    fn plain(outcome: Result<T, E>) -> Self { Self { outcome, events: Vec::new() } }
}

#[derive(Clone, Debug)]
pub struct ConnectedNode {
    pub identity: NodeIdentity,
    pub visibility: NodeVisibility,
    pub connection_id: u64,
}
#[derive(Debug)]
pub struct SendFailure {
    pub error: Error,
    /// A failed/partial socket write must never trigger automatic replay.
    pub message: Message,
}
#[derive(Debug)]
pub enum Delivery {
    /// Local mailbox admission, not remote execution or a business reply.
    Admitted { connection_id: u64, destination: RemoteActor, request_id: u128 },
    /// Caller owns the complete frame; the manager does not queue/retry it.
    Rejected { connection_id: u64, rejection: RejectedMessage },
}
struct Session { lifecycle: NodeConnection, transport: Arc<PeerConnection>, handed_off: bool }
/// Exclusive data-plane handoff. The manager keeps discovery/control custody;
/// its send/receive APIs reject this session after handoff. Shutdown still
/// closes the connection and wakes all managed readers.
pub struct PeerLease{connection:Arc<PeerConnection>,connection_id:u64}
impl PeerLease{
 /// Embed an already authenticated exclusive transport without a discovery
 /// daemon. Allocate the same fresh lifecycle ID used by managed peers.
 pub fn from_connection(connection:PeerConnection)->Result<Self,Error>{
  let mut lifecycle=NodeConnection::new(connection.info().peer.clone(),connection.info().visibility)?;
  let id=lifecycle.begin_connect()?;lifecycle.negotiate_visibility(id,connection.info().visibility)?;
  lifecycle.complete_connect(id,&connection.info().peer)?;
  Ok(Self{connection:Arc::new(connection),connection_id:id})
 }
 #[cfg(test)]
 pub(crate) fn testing(connection:PeerConnection,connection_id:u64)->Self{Self{connection:Arc::new(connection),connection_id}}
 pub fn connection_id(&self)->u64{self.connection_id}
 pub fn info(&self)->&crate::transport::SessionInfo{self.connection.info()}
 pub fn read_timeout(&self)->Duration{self.connection.read_timeout()}
 pub fn send_frame_limit(&self)->usize{self.connection.send_frame_limit()}
 pub(crate) fn enable_actor_stream(&self)->Result<(),TransportError>{self.connection.enable_actor_stream()}
 pub(crate) fn adopt_reactor(&self,reactor:&crate::transport::reactor::Handle)->Result<(),TransportError>{
  reactor.adopt(self.connection_id,Arc::clone(&self.connection))
 }
 pub(crate) fn submit_idle_owned(&self,messages:Vec<Message>,ack:crate::transport::reactor::Ack)->std::result::Result<Option<crate::transport::reactor::Immediate>,crate::transport::reactor::SubmissionFailure>{self.connection.submit_idle_owned(messages,ack)}
 pub(crate) fn send_batch_reusing(&self,messages:Vec<Message>,receipt:&mut crate::transport::receipt::Receipt)->std::result::Result<Vec<SendReceipt>,crate::transport::BatchFailure>{self.connection.send_batch_reusing(messages,receipt)}
 pub fn send_batch(&self,messages:&[&Message])->std::result::Result<Vec<SendReceipt>,crate::transport::BatchFailure>{self.connection.send_batch(messages)}
 pub fn is_open(&self)->bool{self.connection.is_open()}
 pub(crate) fn open_flag(&self)->Arc<std::sync::atomic::AtomicBool>{self.connection.open_flag()}
 pub fn send(&self,message:&Message)->Result<SendReceipt,TransportError>{self.connection.send(message)}
 pub fn receive(&self)->Result<Message,TransportError>{self.connection.receive()}
 pub fn close(&self)->Result<bool,TransportError>{self.connection.close()}
}
impl Drop for PeerLease{fn drop(&mut self){let _=self.connection.close();}}
impl Session {
    fn snapshot(&self) -> ConnectedNode {
        ConnectedNode { identity: self.lifecycle.peer().clone(), visibility: self.lifecycle.visibility(),
            connection_id: self.lifecycle.connection_id() }
    }
}

/// Single-owner blocking driver. Store it on an administrative thread or
/// isolated blocking pool, never in a VM cooperative Actor handler.
#[must_use = "keep the node manager alive and call shutdown to observe closing events"]
pub struct NodeManager {
    config: ManagerConfig,
    discovery: DiscoveryClient,
    local_discovery: DiscoveryClient,
    advertised: SocketAddr,
    registration: Option<Registration>,
    listener: Option<TcpListener>,
    address: SocketAddr,
    router: RemoteMailboxRouter,
    sessions: BTreeMap<NodeName, Session>,
}
impl NodeManager {
    /// Explicitly binds the distribution listener and registers its actual
    /// port. If registration fails, the listener is dropped before return.
    pub fn bind(config: ManagerConfig, discovery: DiscoveryClient) -> Result<Self, Error> {
        Self::bind_with_peer_discovery(config, discovery.clone(), discovery)
    }
    /// Registration belongs to this host; peer lookups can use a distinct
    /// host's read-only registry. No message is forwarded by either registry.
    pub fn bind_with_peer_discovery(config: ManagerConfig, local: DiscoveryClient, discovery: DiscoveryClient) -> Result<Self, Error> {
        config.validate()?;
        let router = RemoteMailboxRouter::new(config.node.identity.clone(), config.export_capacity)
            .map_err(Error::Mailbox)?;
        let listener = TcpListener::bind(config.listen)?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let mut advertised = config.advertise.unwrap_or(address);
        if advertised.port() == 0 { advertised.set_port(address.port()); }
        let registration = local.register(config.node.identity.clone(), advertised)?;
        Ok(Self { config, discovery, local_discovery: local, advertised, registration: Some(registration), listener: Some(listener),
            address, router, sessions: BTreeMap::new() })
    }
    pub fn identity(&self) -> &NodeIdentity { &self.config.node.identity }
    pub(crate) fn set_cookie(&mut self, cookie: Cookie) {
        self.config.transport.cookie = Some(cookie);
        self.config.transport.policy = TransportPolicy::Cookie;
    }
    pub fn local_addr(&self) -> SocketAddr { self.address }
    pub fn advertised_addr(&self) -> SocketAddr { self.advertised }
    pub fn router(&self) -> &RemoteMailboxRouter { &self.router }
    pub fn registration(&self) -> Option<&DiscoveryEntry> {
        self.registration.as_ref().map(Registration::entry)
    }
    /// Nonblocking local lease observation, independent of peer health.
    pub fn registration_alive(&mut self) -> Result<bool, Error> {
        let alive = self.registration.as_ref().map(Registration::check_alive).transpose();
        match alive {
            Ok(Some(true)) => Ok(true),
            Ok(_) => { self.registration.take(); Ok(false) },
            Err(error) => { self.registration.take(); Err(error.into()) },
        }
    }
    /// Re-register this still-running node without changing its identity or
    /// port. A conflicting registration is never overwritten.
    pub fn restore_registration(&mut self, timeout: Duration) -> Result<u64, Error> {
        if self.listener.is_none() { return Err(Error::Closed); }
        if self.registration_alive()? { return Ok(self.registration.as_ref().unwrap().entry().generation); }
        let client = self.local_discovery.with_io_timeout(timeout)?;
        let registration = client.register(self.identity().clone(), self.advertised)?;
        let generation = registration.entry().generation;
        self.registration = Some(registration); Ok(generation)
    }
    /// Reap a data-plane-observed close. Closing reasons stay tied to the
    /// exact handed-off session, never a replacement sharing the same name.
    pub fn observe_handoff_closed(&mut self, name: &NodeName, id: u64, reason: DownReason) -> DriverReport<()> {
        if let Err(error) = self.session(name, id) { return DriverReport::plain(Err(error)); }
        let session = &self.sessions[name];
        if !session.handed_off || session.transport.is_open() {
            return DriverReport::plain(Err(Error::InvalidConfig("handoff transport must already be closed")));
        }
        let (events, error) = finish_session(self.sessions.remove(name).unwrap(), reason);
        DriverReport { outcome: error.map_or(Ok(()), Err), events }
    }
    /// Observed connected sessions, sorted by name. This does not poll the
    /// socket or imply application health. Hidden sessions are opt-in here.
    pub fn connected_nodes(&self, include_hidden: bool) -> Vec<ConnectedNode> {
        self.sessions.values().filter(|session| include_hidden || session.lifecycle.in_default_node_list())
            .map(Session::snapshot).collect()
    }
    pub fn handoff(&mut self,name:&NodeName,connection_id:u64)->Result<PeerLease,Error>{
        self.session(name,connection_id)?;
        let session=self.sessions.get_mut(name).ok_or(Error::NotConnected)?;
        if session.handed_off{return Err(Error::DataPlaneOwned);}
        session.handed_off=true;Ok(PeerLease{connection:Arc::clone(&session.transport),connection_id})
    }
    fn expected(&self, name: &NodeName, deadline: Option<Instant>) -> Result<DiscoveryEntry, Error> {
        if self.listener.is_none() { return Err(Error::Closed); }
        if name == &self.identity().name { return Err(Error::SelfConnection); }
        if self.sessions.contains_key(name) { return Err(Error::AlreadyConnected); }
        if self.sessions.len() >= self.config.max_peers { return Err(Error::Capacity); }
        let entry = match deadline {Some(deadline)=>self.discovery.lookup_before(name,deadline)?,None=>self.discovery.lookup(name)?}.ok_or(Error::PeerNotFound)?;
        if self.config.transport.policy == TransportPolicy::LocalDev && !entry.address.ip().is_loopback() {
            return Err(Error::InvalidConfig("LocalDev cannot dial a non-loopback discovery entry"));
        }
        if entry.identity.id == self.identity().id { return Err(Error::SelfConnection); }
        if self.sessions.values().any(|session| session.lifecycle.peer().id == entry.identity.id) {
            return Err(Error::IdentityInUse);
        }
        Ok(entry)
    }
    pub fn connect(&mut self, name: &NodeName) -> DriverReport<ConnectedNode> {
        self.establish(name, false, None)
    }
    /// Wait for one connection and require the named, discovered incarnation
    /// in its hello. An unexpected initiator is rejected, not auto-discovered.
    pub fn accept(&mut self, expected_name: &NodeName) -> DriverReport<ConnectedNode> {
        self.establish(expected_name, true, None)
    }
    /// All lookup/connect/accept/hello work shares this absolute deadline.
    pub fn establish_before(&mut self,name:&NodeName,accepting:bool,deadline:Instant)->DriverReport<ConnectedNode>{self.establish(name,accepting,Some(deadline))}
    /// Long-lived administrative listeners resolve the named incarnation
    /// after accept, so sequential short-lived clients cannot leave a stale
    /// discovery snapshot pinned while waiting for their next connection.
    pub fn accept_current_before(&mut self,name:&NodeName,deadline:Instant)->DriverReport<ConnectedNode>{
        match self.accept_socket(Some(deadline)){
            Ok(stream)=>self.establish_stream(name,true,Some(deadline),Some(stream)),
            Err(error)=>DriverReport::plain(Err(error)),
        }
    }
    fn establish(&mut self, name: &NodeName, accepting: bool, deadline: Option<Instant>) -> DriverReport<ConnectedNode> {
        self.establish_stream(name,accepting,deadline,None)
    }
    fn establish_stream(&mut self, name: &NodeName, accepting: bool, deadline: Option<Instant>,accepted:Option<TcpStream>) -> DriverReport<ConnectedNode> {
        let located = match self.expected(name, deadline) {
            Ok(expected) => expected, Err(error) => return DriverReport::plain(Err(error)),
        };
        let expected = located.identity;
        let mut lifecycle = match NodeConnection::new(expected.clone(), self.config.node.visibility) {
            Ok(lifecycle) => lifecycle, Err(error) => return DriverReport::plain(Err(error.into())),
        };
        let connection_id = match lifecycle.begin_connect() {
            Ok(id) => id, Err(error) => return DriverReport::plain(Err(error.into())),
        };
        let result = (|| {
            let stream = if accepting { match accepted{Some(stream)=>stream,None=>self.accept_socket(deadline)?} } else {
                // Resolve again immediately before connect, fencing a registry
                // replacement between the initial lookup and socket creation.
                let entry = match deadline {Some(deadline)=>self.discovery.lookup_before(name,deadline)?,None=>self.discovery.lookup(name)?}.ok_or(Error::PeerNotFound)?;
                if entry.identity != expected || entry.address != located.address || entry.generation != located.generation {
                    return Err(Error::Node(NodeError::PeerMismatch));
                }
                let timeout=deadline.map_or(self.config.connect_timeout,|at|at.saturating_duration_since(Instant::now()).min(self.config.connect_timeout));
                if timeout.is_zero(){return Err(io::Error::new(io::ErrorKind::TimedOut,"node connection deadline exceeded").into());}
                TcpStream::connect_timeout(&entry.address, timeout)?
            };
            let local = self.identity().clone();let options = self.config.transport.clone();
            match(accepting,deadline){
                (true,Some(at))=>PeerConnection::accept_before(stream,local,expected.clone(),options,at).map_err(Error::from),
                (false,Some(at))=>PeerConnection::connect_before(stream,local,expected.clone(),options,at).map_err(Error::from),
                (true,None)=>PeerConnection::accept(stream,local,expected.clone(),options).map_err(Error::from),
                (false,None)=>PeerConnection::connect(stream,local,expected.clone(),options).map_err(Error::from),
            }
        })();
        match result {
            Ok(transport) => {
                let completed = lifecycle.negotiate_visibility(connection_id, transport.info().visibility)
                    .and_then(|()| lifecycle.complete_connect(connection_id, &transport.info().peer));
                match completed {
                    Ok(event) => {
                        let session = Session { lifecycle, transport:Arc::new(transport), handed_off:false };let snapshot = session.snapshot();
                        self.sessions.insert(name.clone(), session);
                        DriverReport { outcome: Ok(snapshot), events: vec![event] }
                    }
                    Err(error) => {
                        let _ = transport.close();
                        let events = lifecycle.transport_closed(connection_id, DownReason::IdentityMismatch)
                            .ok().flatten().into_iter().collect();
                        DriverReport { outcome: Err(error.into()), events }
                    }
                }
            }
            Err(error) => {
                let events = lifecycle.transport_closed(connection_id, reason(&error))
                    .ok().flatten().into_iter().collect();
                DriverReport { outcome: Err(error), events }
            }
        }
    }
    fn accept_socket(&self, limit: Option<Instant>) -> Result<TcpStream, Error> {
        let listener = self.listener.as_ref().ok_or(Error::Closed)?;
        let configured=Instant::now()+self.config.accept_timeout;let deadline=limit.map_or(configured,|limit|limit.min(configured));
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Ok(stream),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "node accept deadline exceeded").into());
                    }
                    thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                Err(error) => return Err(error.into()),
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "node accept deadline exceeded").into());
            }
        }
    }
    fn session(&self, name: &NodeName, connection_id: u64) -> Result<&Session, Error> {
        if self.listener.is_none() { return Err(Error::Closed); }
        let session = self.sessions.get(name).ok_or(Error::NotConnected)?;
        if connection_id == 0 || session.lifecycle.connection_id() != connection_id {
            return Err(Error::StaleSession);
        }
        Ok(session)
    }
    pub fn send(&mut self, name: &NodeName, connection_id: u64, message: Message)
        -> DriverReport<SendReceipt, SendFailure>
    {
        let result = self.session(name, connection_id).and_then(|session|
            if session.handed_off{Err(Error::DataPlaneOwned)}else{session.transport.send(&message).map_err(Error::from)});
        let events = self.reap_closed(name, connection_id, result.as_ref().err());
        DriverReport { outcome: result.map_err(|error| SendFailure { error, message }), events }
    }
    pub fn recv_and_route(&mut self, name: &NodeName, connection_id: u64) -> DriverReport<Delivery> {
        let result = self.session(name, connection_id).and_then(|session|
            if session.handed_off{Err(Error::DataPlaneOwned)}else{session.transport.receive().map(|message| (session.lifecycle.peer().clone(), message)).map_err(Error::from)});
        match result {
            Ok((peer, message)) => {
                let destination = message.destination;let request_id = message.request_id;
                let delivery = match self.router.try_deliver(&peer, message) {
                    Ok(()) => Delivery::Admitted { connection_id, destination, request_id },
                    Err(rejection) => Delivery::Rejected { connection_id, rejection },
                };
                DriverReport::plain(Ok(delivery))
            }
            Err(error) => {
                let events = self.reap_closed(name, connection_id, Some(&error));
                DriverReport { outcome: Err(error), events }
            }
        }
    }
    fn reap_closed(&mut self, name: &NodeName, connection_id: u64, error: Option<&Error>) -> Vec<NodeEvent> {
        let closed = self.sessions.get(name).is_some_and(|session|
            session.lifecycle.connection_id() == connection_id && !session.transport.is_open());
        if !closed { return Vec::new(); }
        let reason = error.map(reason).unwrap_or(DownReason::TransportLost);
        let Some(session) = self.sessions.remove(name) else { return Vec::new(); };
        finish_session(session, reason).0
    }
    /// Stale connection IDs cannot disconnect a replacement of the same name.
    pub fn disconnect(&mut self, name: &NodeName, connection_id: u64) -> DriverReport<()> {
        if let Err(error) = self.session(name, connection_id) { return DriverReport::plain(Err(error)); }
        let Some(mut session) = self.sessions.remove(name) else { return DriverReport::plain(Err(Error::NotConnected)); };
        let _ = session.lifecycle.request_disconnect();
        let (events, error) = finish_session(session, DownReason::ExplicitDisconnect);
        DriverReport { outcome: error.map_or(Ok(()), Err), events }
    }
    /// Close ingress, release the discovery lease and return every remaining
    /// NodeDown event, even if some socket shutdowns report errors. Idempotent.
    pub fn shutdown(&mut self) -> DriverReport<()> {
        drop(self.listener.take());
        let mut events = Vec::with_capacity(self.sessions.len());let mut first_error = None;
        for (_, session) in std::mem::take(&mut self.sessions) {
            let (mut closing, error) = finish_session(session, DownReason::Shutdown);
            events.append(&mut closing);
            if first_error.is_none() { first_error = error; }
        }
        if let Some(registration) = self.registration.take() {
            if let Err(error) = registration.close() {
                if first_error.is_none() { first_error = Some(Error::Discovery(error)); }
            }
        }
        DriverReport { outcome: first_error.map_or(Ok(()), Err), events }
    }
}
fn finish_session(mut session: Session, reason: DownReason) -> (Vec<NodeEvent>, Option<Error>) {
    // Closing a transport seals both directions before the closing event.
    // There is no manager-side buffered input which could survive NodeDown.
    let mut error = session.transport.close().err().map(Error::Transport);
    let events = match session.lifecycle.transport_closed(session.lifecycle.connection_id(), reason) {
        Ok(event) => event.into_iter().collect(),
        Err(failure) => { if error.is_none() { error = Some(Error::Node(failure)); } Vec::new() }
    };
    (events, error)
}
fn reason(error: &Error) -> DownReason {
    match error {
        Error::Transport(TransportError::Rejected(RejectReason::Unauthorized | RejectReason::MissingCookie)) => DownReason::AuthenticationFailed,
        Error::Node(NodeError::PeerMismatch) => DownReason::IdentityMismatch,
        Error::Transport(TransportError::Rejected(RejectReason::ExpectedIdentityMismatch
            | RejectReason::IdentityChanged | RejectReason::IncomingRoute)) => DownReason::IdentityMismatch,
        Error::Transport(TransportError::Rejected(_)) => DownReason::ProtocolError,
        _ => DownReason::TransportLost,
    }
}
impl Drop for NodeManager {
    fn drop(&mut self) {
        // Applications requiring lifecycle notifications must call shutdown.
        // Abandoning the owner still closes sockets and its registration lease.
        drop(self.listener.take());
        for session in self.sessions.values() { let _ = session.transport.close(); }
        drop(self.registration.take());
    }
}
