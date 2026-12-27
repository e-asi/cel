//! Local node-port discovery, using cel's own protocol (not Erlang EPMD).
//!
//! These are blocking administrative APIs. Run them in a dedicated process,
//! thread, or blocking pool, never on a VM cooperative scheduler worker.
//! Discovery only maps a name to a distribution address; it does not forward
//! messages. Remote read-only queries are explicitly enabled for trusted
//! networks. Registration stays on a loopback control connection.
use crate::cookie::Cookie;
use crate::node::{NodeIdentity, NodeName};
use crate::NodeId;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_DISCOVERY_PORT: u16 = 45_369;
pub const MAX_NAME_BYTES: usize = crate::node::MAX_NODE_NAME_BYTES;
pub const MAX_LIST_ENTRIES: usize = u16::MAX as usize;
pub const MAX_FRAME_PAYLOAD: usize = 1024 * 1024;
const MAX_REQUEST_PAYLOAD: usize = 64 * 1024;
const MAGIC: &[u8; 8] = b"CELDIS01";
const VERSION: u16 = 1;
const REGISTER: u8 = 1;
const LOOKUP: u8 = 2;
const LIST: u8 = 3;
const RESPONSE: u8 = 0x80;
const FLAG_AUTH_HMAC: u8 = 0x01;
const AUTH_TIMESTAMP_BYTES: usize = 8;
const AUTH_NONCE_BYTES: usize = 16;
const AUTH_TAG_BYTES: usize = 32;
const AUTH_TRAILER_BYTES: usize = AUTH_TIMESTAMP_BYTES + AUTH_NONCE_BYTES + AUTH_TAG_BYTES;
const AUTH_MAX_CLOCK_SKEW_MS: u64 = 30_000;
const AUTH_REPLAY_RETENTION: Duration = Duration::from_secs(60);
const AUTH_MAX_REPLAY_ENTRIES: usize = 8_192;
const AUTH_DOMAIN: &[u8] = b"cel-discovery-v1\0";
const HEADER_SIZE: usize = 16;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    NotFound = 1,
    AlreadyRegistered = 2,
    Busy = 3,
    InvalidRequest = 4,
    Exhausted = 5,
    Unauthorized = 6,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    InvalidConfig(&'static str),
    InvalidIdentity,
    Protocol(&'static str),
    Remote(Status),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "discovery I/O: {error}"),
            Self::InvalidConfig(message) => write!(f, "discovery configuration: {message}"),
            Self::InvalidIdentity => f.write_str("invalid discovery node identity"),
            Self::Protocol(message) => write!(f, "discovery protocol: {message}"),
            Self::Remote(status) => write!(f, "discovery rejected request: {status:?}"),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self { Self::Io(error) }
}

#[derive(Clone, Debug)]
pub struct DiscoveryEntry {
    pub identity: NodeIdentity,
    pub address: SocketAddr,
    /// A registry-local lease generation, distinct from node incarnation.
    pub generation: u64,
}

#[derive(Clone, Debug)]
pub struct DiscoveryConfig {
    /// Port zero is useful when embedding the service. The CLI uses 45369.
    pub listen: SocketAddr,
    pub max_connections: usize,
    pub max_registrations: usize,
    /// Bounds each initial request/response and each lease disconnect check.
    /// An idle, still-connected registration is not expired by this timeout.
    pub io_timeout: Duration,
    /// Accept remote LOOKUP/LIST and advertise non-loopback distribution
    /// endpoints. Remote REGISTER is always rejected.
    pub allow_remote_queries: bool,
    /// Optional shared secret. When set, every REGISTER/LOOKUP/LIST request
    /// must carry a valid HMAC-SHA256 tag signed with this cookie.
    pub cookie: Option<Cookie>,
}
impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 4096,
            max_registrations: 2048,
            io_timeout: DEFAULT_TIMEOUT,
            allow_remote_queries: false,
            cookie: None,
        }
    }
}
impl DiscoveryConfig {
    pub fn validate(&self) -> Result<(), Error> {
        if self.allow_remote_queries { validate_endpoint(self.listen, true, true)?; }
        else {
            if !self.listen.ip().is_loopback() {
                return Err(Error::InvalidConfig("non-loopback discovery listener requires --allow-remote-queries"));
            }
            loopback_address(self.listen, true)?;
        }
        timeout(self.io_timeout)?;
        if self.max_connections < 2 {
            return Err(Error::InvalidConfig("connection limit must be >= 2"));
        }
        if self.max_registrations == 0
            || self.max_registrations >= self.max_connections
        {
            return Err(Error::InvalidConfig(
                "registration limit must be positive and below connection limit",
            ));
        }
        Ok(())
    }
}

fn timeout(value: Duration) -> Result<(), Error> {
    if value.is_zero() {
        return Err(Error::InvalidConfig("timeout must be positive"));
    }
    Ok(())
}
fn loopback_address(address: SocketAddr, allow_zero_port: bool) -> Result<(), Error> {
    validate_endpoint(address, false, allow_zero_port)?;
    if !address.ip().is_loopback() || (!allow_zero_port && address.port() == 0) {
        return Err(Error::InvalidConfig("a loopback address and nonzero port are required"));
    }
    if let SocketAddr::V6(address) = address {
        if address.scope_id() != 0 || address.flowinfo() != 0 {
            return Err(Error::InvalidConfig("IPv6 scope and flow information must be zero"));
        }
    }
    Ok(())
}
/// Wire addresses cannot carry a zone identifier. Wildcard addresses are
/// meaningful only for binding; never publish or dial them.
pub fn validate_endpoint(address: SocketAddr, wildcard: bool, zero_port: bool) -> Result<(), Error> {
    if !wildcard && address.ip().is_unspecified() {
        return Err(Error::InvalidConfig("wildcard IP is only valid for listening; advertise/query requires a concrete IP"));
    }
    if address.ip().is_multicast() || matches!(address.ip(), IpAddr::V4(ip) if ip.is_broadcast()) {
        return Err(Error::InvalidConfig("multicast/broadcast endpoints are unsupported"));
    }
    if !zero_port && address.port() == 0 { return Err(Error::InvalidConfig("endpoint requires a nonzero port")); }
    if let SocketAddr::V6(address) = address {
        if address.scope_id() != 0 || address.flowinfo() != 0
            || address.ip().to_ipv4_mapped().is_some() || address.ip().is_unicast_link_local()
        {
            return Err(Error::InvalidConfig("scoped, link-local and IPv4-mapped IPv6 endpoints are unsupported"));
        }
    }
    Ok(())
}
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct ReplayCache {
    seen: HashMap<[u8; AUTH_NONCE_BYTES], Instant>,
    order: VecDeque<([u8; AUTH_NONCE_BYTES], Instant)>,
}
impl ReplayCache {
    fn new() -> Self {
        Self { seen: HashMap::new(), order: VecDeque::new() }
    }
    fn check_and_record(&mut self, nonce: [u8; AUTH_NONCE_BYTES], now: Instant) -> bool {
        while let Some((old_nonce, recorded_at)) = self.order.front().copied() {
            if now.saturating_duration_since(recorded_at) <= AUTH_REPLAY_RETENTION {
                break;
            }
            self.order.pop_front();
            if self.seen.get(&old_nonce).copied() == Some(recorded_at) {
                self.seen.remove(&old_nonce);
            }
        }
        if self.seen.contains_key(&nonce) {
            return false;
        }
        if self.seen.len() >= AUTH_MAX_REPLAY_ENTRIES {
            if let Some((evicted, recorded_at)) = self.order.pop_front() {
                if self.seen.get(&evicted).copied() == Some(recorded_at) {
                    self.seen.remove(&evicted);
                }
            }
        }
        self.seen.insert(nonce, now);
        self.order.push_back((nonce, now));
        true
    }
}
#[repr(align(64))]
struct AlignedReplayShard(Mutex<ReplayCache>);

struct ShardedReplayCache {
    shards: [AlignedReplayShard; 16],
}

impl ShardedReplayCache {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| AlignedReplayShard(Mutex::new(ReplayCache::new()))),
        }
    }

    #[inline]
    fn check_and_record(&self, nonce: [u8; AUTH_NONCE_BYTES], now: Instant) -> bool {
        let idx = ((nonce[0] ^ nonce[7]) as usize) & 15;
        locked(&self.shards[idx].0).check_and_record(nonce, now)
    }
}

struct Registry {
    snapshot: arc_swap::ArcSwap<BTreeMap<String, DiscoveryEntry>>,
    write_state: Mutex<RegistryState>,
    replay: ShardedReplayCache,
    limit: usize,
}
struct RegistryState {
    next_generation: u64,
    entries: BTreeMap<String, DiscoveryEntry>,
}
impl Registry {
    fn register(
        self: &Arc<Self>, identity: NodeIdentity, address: SocketAddr,
    ) -> Result<(DiscoveryEntry, Lease), Status> {
        let mut state = locked(&self.write_state);
        let name = identity.name.as_str().to_owned();
        if state.entries.contains_key(&name) { return Err(Status::AlreadyRegistered); }
        if state.entries.len() >= self.limit { return Err(Status::Busy); }
        let generation = state.next_generation;
        state.next_generation = generation.checked_add(1).ok_or(Status::Exhausted)?;
        let entry = DiscoveryEntry { identity, address, generation };
        state.entries.insert(name.clone(), entry.clone());
        self.snapshot.store(Arc::new(state.entries.clone()));
        let lease = Lease { registry: Arc::clone(self), name, generation };
        Ok((entry, lease))
    }
}
struct Lease {
    registry: Arc<Registry>,
    name: String,
    generation: u64,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = locked(&self.registry.write_state);
        if state.entries.get(&self.name).map(|entry| entry.generation) == Some(self.generation) {
            state.entries.remove(&self.name);
            self.registry.snapshot.store(Arc::new(state.entries.clone()));
        }
    }
}

struct ConnectionPermit(Arc<AtomicUsize>);
impl ConnectionPermit {
    fn acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        counter.try_update(Ordering::AcqRel, Ordering::Acquire, |value| {
            (value < limit).then_some(value + 1)
        }).ok().map(|_| Self(Arc::clone(counter)))
    }
}
impl Drop for ConnectionPermit {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); }
}

/// A bounded, standalone blocking registry. No listener is started by creation
/// of a client or by loading this module; `bind` explicitly opens the listener.
pub struct DiscoveryServer {
    listener: TcpListener,
    config: DiscoveryConfig,
    registry: Arc<Registry>,
}
/// Test-only embedded registry with explicit, joined shutdown. It uses the
/// real protocol handler and never leaves a daemon or detached worker.
#[cfg(test)]
pub(crate) struct TestRegistry{
 pub address:SocketAddr,stop:Arc<std::sync::atomic::AtomicBool>,thread:Option<thread::JoinHandle<()>>,
}
#[cfg(test)]
impl TestRegistry{
 pub fn start()->Self{
  let server=DiscoveryServer::bind(DiscoveryConfig{io_timeout:Duration::from_millis(100),..Default::default()}).unwrap();
  let address=server.local_addr().unwrap();server.listener.set_nonblocking(true).unwrap();
  let stop=Arc::new(std::sync::atomic::AtomicBool::new(false));let worker=Arc::clone(&stop);
  let thread=thread::spawn(move||{
   let mut workers=Vec::new();let mut streams=Vec::new();
   while !worker.load(Ordering::Acquire){
    match server.listener.accept(){
     Ok((stream,_))=>{
      configure(&stream,server.config.io_timeout).unwrap();streams.push(stream.try_clone().unwrap());
      let registry=Arc::clone(&server.registry);let timeout=server.config.io_timeout;
      workers.push(thread::spawn(move||{let _=serve_connection(stream,registry,timeout,false,None);}));
     },
     Err(error) if error.kind()==io::ErrorKind::WouldBlock=>thread::sleep(Duration::from_millis(2)),
     Err(error)=>panic!("test registry: {error}"),
    }
   }
   for stream in streams{let _=stream.shutdown(Shutdown::Both);}
   for worker in workers{worker.join().unwrap();}
  });
  Self{address,stop,thread:Some(thread)}
 }
}
#[cfg(test)]
impl Drop for TestRegistry{
 fn drop(&mut self){self.stop.store(true,Ordering::Release);if let Some(thread)=self.thread.take(){thread.join().unwrap();}}
}
impl DiscoveryServer {
    pub fn bind(config: DiscoveryConfig) -> Result<Self, Error> {
        config.validate()?;
        let listener = TcpListener::bind(config.listen)?;
        Ok(Self {
            listener,
            registry: Arc::new(Registry {
                snapshot: arc_swap::ArcSwap::from_pointee(BTreeMap::new()),
                write_state: Mutex::new(RegistryState { next_generation: 1, entries: BTreeMap::new() }),
                replay: ShardedReplayCache::new(),
                limit: config.max_registrations,
            }),
            config,
        })
    }
    pub fn local_addr(&self) -> Result<SocketAddr, Error> { Ok(self.listener.local_addr()?) }

    /// Serve until a listener error or process termination. Every accepted
    /// connection has its own bounded blocking worker, separate from VM tasks.
    /// The foreground CLI uses the platform's normal Ctrl-C process handling.
    pub fn run(self) -> Result<(), Error> {
        let active = Arc::new(AtomicUsize::new(0));
        loop {
            let (stream, peer) = match self.listener.accept() {
                Ok(connection) => connection,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    ) =>
                {
                    continue;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) || matches!(error.raw_os_error(), Some(24 | 23 | 12 | 105)) =>
                {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !self.config.allow_remote_queries && !peer.ip().is_loopback() { continue; }
            let Some(permit) = ConnectionPermit::acquire(&active, self.config.max_connections) else {
                // Dropping immediately bounds admission even when a peer never reads.
                continue;
            };
            if configure(&stream, self.config.io_timeout).is_err() { continue; }
            let registry = Arc::clone(&self.registry);
            let io_timeout = self.config.io_timeout;
            let network = self.config.allow_remote_queries;
            let cookie = self.config.cookie.clone();
            // A failed spawn drops the closure and its permit/stream as well.
            let _ = thread::Builder::new().name("cel-discovery".into()).spawn(move || {
                let _permit = permit;
                let _ = serve_connection(stream, registry, io_timeout, network, cookie.as_ref());
            });
        }
    }
}
fn configure(stream: &TcpStream, timeout: Duration) -> Result<(), Error> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.set_nodelay(true)?;
    Ok(())
}

fn serve_connection(
    mut stream: TcpStream, registry: Arc<Registry>, io_timeout: Duration, network: bool,
    cookie: Option<&Cookie>,
) -> Result<(), Error> {
    let (operation, flags, raw_payload) = read_frame(&mut stream)?;
    let payload = match verify_request_auth(operation, flags, &raw_payload, cookie, &registry.replay) {
        Ok(body) => body,
        Err(status) => return respond(&mut stream, operation, Err(status)),
    };
    match operation {
        REGISTER => {
            if !stream.peer_addr()?.ip().is_loopback() {
                return respond(&mut stream, REGISTER, Err(Status::InvalidRequest));
            }
            let request = (|| {
                let mut input = Input::new(payload);
                let identity = input.identity()?;
                let address = input.address()?;
                if !network { loopback_address(address, false)?; }
                input.end()?;
                Ok::<_, Error>((identity, address))
            })();
            let (identity, address) = match request {
                Ok(request) => request,
                Err(_) => return respond(&mut stream, REGISTER, Err(Status::InvalidRequest)),
            };
            let (entry, _lease) = match registry.register(identity, address) {
                Ok(registration) => registration,
                Err(status) => return respond(&mut stream, REGISTER, Err(status)),
            };
            respond(&mut stream, REGISTER, Ok(entry.generation.to_be_bytes().to_vec()))?;
            stream.set_read_timeout(Some(io_timeout))?;
            // A registration connection has no further requests. Idle timeouts
            // only let the worker check again; they do not revoke a live lease.
            // Any extra byte, EOF or permanent I/O error closes this exact lease.
            let mut byte = [0u8; 1];
            loop {
                match stream.read(&mut byte) {
                    Ok(_) => return Ok(()),
                    Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        LOOKUP => {
            let mut input = Input::new(payload);
            let name = match input.name().and_then(|name| { input.end()?; Ok(name) }) {
                Ok(name) => name,
                Err(_) => return respond(&mut stream, LOOKUP, Err(Status::InvalidRequest)),
            };
            let entry = registry.snapshot.load().get(name.as_str()).cloned();
            let result = match entry {
                Some(entry) => { let mut body = Vec::new(); put_entry(&mut body, &entry)?; Ok(body) }
                None => Err(Status::NotFound),
            };
            respond(&mut stream, LOOKUP, result)
        }
        LIST => {
            let mut input = Input::new(payload);
            let limit = match input.u16().and_then(|limit| { input.end()?; Ok(usize::from(limit)) }) {
                Ok(limit) if (1..=MAX_LIST_ENTRIES).contains(&limit) => limit,
                _ => return respond(&mut stream, LIST, Err(Status::InvalidRequest)),
            };
            let entries: Vec<_> = registry.snapshot.load().values().take(limit).cloned().collect();
            let mut body = Vec::new();
            body.extend_from_slice(&(entries.len() as u16).to_be_bytes());
            for entry in entries { put_entry(&mut body, &entry)?; }
            respond(&mut stream, LIST, Ok(body))
        }
        _ => Err(Error::Protocol("unexpected request operation")),
    }
}

/// A blocking administrative client. Short-lived query connections are
/// separate from the TCP connection owned by a `Registration`.
#[derive(Clone, Debug)]
pub struct DiscoveryClient {
    address: SocketAddr,
    timeout: Duration,
    registration: bool,
    cookie: Option<Cookie>,
}
impl DiscoveryClient {
    pub fn new(address: SocketAddr) -> Result<Self, Error> {
        Self::with_timeout(address, DEFAULT_TIMEOUT)
    }
    pub fn with_timeout(address: SocketAddr, io_timeout: Duration) -> Result<Self, Error> {
        loopback_address(address, false)?;
        timeout(io_timeout)?;
        Ok(Self { address, timeout: io_timeout, registration: true, cookie: None })
    }
    /// Read-only client for a named peer host's registry. Never registers a
    /// node remotely, even if the supplied endpoint happens to be loopback.
    pub fn for_queries(address: SocketAddr, io_timeout: Duration) -> Result<Self, Error> {
        validate_endpoint(address, false, false)?;
        timeout(io_timeout)?;
        Ok(Self { address, timeout: io_timeout, registration: false, cookie: None })
    }
    pub fn with_io_timeout(&self, io_timeout: Duration) -> Result<Self, Error> {
        timeout(io_timeout)?;
        Ok(Self { timeout: io_timeout, ..self.clone() })
    }
    pub fn with_cookie(mut self, cookie: Option<Cookie>) -> Self {
        self.cookie = cookie;
        self
    }
    fn connect(&self) -> Result<TcpStream, Error> {
        let stream = TcpStream::connect_timeout(&self.address, self.timeout)?;
        configure(&stream, self.timeout)?;
        Ok(stream)
    }
    fn connect_before(&self, deadline: Instant) -> Result<TcpStream, Error> {
        let stream = TcpStream::connect_timeout(&self.address, remaining(deadline)?.min(self.timeout))?;
        configure(&stream, remaining(deadline)?.min(self.timeout))?;
        Ok(stream)
    }
    pub fn register(&self, identity: NodeIdentity, address: SocketAddr) -> Result<Registration, Error> {
        self.register_before(identity, address, Instant::now() + self.timeout)
    }
    pub fn register_before(&self, identity: NodeIdentity, address: SocketAddr, deadline: Instant) -> Result<Registration, Error> {
        if !self.registration { return Err(Error::InvalidConfig("query-only discovery client cannot register")); }
        identity.validate().map_err(|_| Error::InvalidIdentity)?;
        validate_endpoint(address, false, false)?;
        let mut payload = Vec::new();
        put_identity(&mut payload, &identity)?;
        put_address(&mut payload, address)?;
        let mut stream = self.connect_before(deadline)?;
        write_request_before(&mut stream, REGISTER, &payload, self.cookie.as_ref(), deadline)?;
        let body = decode_response(read_frame_before(&mut stream, deadline)?, REGISTER)?;
        let mut input = Input::new(&body);
        let generation = input.u64()?;
        input.end()?;
        if generation == 0 { return Err(Error::Protocol("zero lease generation")); }
        // The remaining lease protocol is passive. Polling EOF must never
        // block a node maintenance thread or consume a future protocol byte.
        stream.set_nonblocking(true)?;
        Ok(Registration {
            entry: DiscoveryEntry { identity, address, generation },
            stream: Some(stream),
        })
    }
    pub fn lookup(&self, name: &NodeName) -> Result<Option<DiscoveryEntry>, Error> {
        self.lookup_before(name, Instant::now() + self.timeout)
    }
    pub fn lookup_before(&self, name: &NodeName, deadline: Instant) -> Result<Option<DiscoveryEntry>, Error> {
        let mut payload = Vec::new();
        put_name(&mut payload, name)?;
        let mut stream = self.connect_before(deadline)?;
        write_request_before(&mut stream, LOOKUP, &payload, self.cookie.as_ref(), deadline)?;
        let body = match decode_response(read_frame_before(&mut stream, deadline)?, LOOKUP) {
            Ok(body) => body,
            Err(Error::Remote(Status::NotFound)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut input = Input::new(&body);
        let entry = input.entry()?;
        input.end()?;
        if entry.identity.name.as_str() != name.as_str() {
            return Err(Error::Protocol("lookup returned a different node name"));
        }
        Ok(Some(entry))
    }
    /// Return at most `limit` entries, sorted by exact node name. The entire
    /// registry is capped at `MAX_LIST_ENTRIES`, so that limit lists all nodes.
    pub fn list(&self, limit: usize) -> Result<Vec<DiscoveryEntry>, Error> {
        if !(1..=MAX_LIST_ENTRIES).contains(&limit) {
            return Err(Error::InvalidConfig("list limit must be in 1..=65535"));
        }
        let mut stream = self.connect()?;
        let deadline = Instant::now() + stream.write_timeout()?.unwrap_or(DEFAULT_TIMEOUT);
        write_request_before(&mut stream, LIST, &(limit as u16).to_be_bytes(), self.cookie.as_ref(), deadline)?;
        let body = response(&mut stream, LIST)?;
        let mut input = Input::new(&body);
        let count = usize::from(input.u16()?);
        if count > limit { return Err(Error::Protocol("list exceeds requested limit")); }
        let mut entries: Vec<DiscoveryEntry> = Vec::with_capacity(count);
        for _ in 0..count {
            let entry = input.entry()?;
            if entries.last().is_some_and(|last| last.identity.name.as_str() >= entry.identity.name.as_str()) {
                return Err(Error::Protocol("list is not strictly ordered"));
            }
            entries.push(entry);
        }
        input.end()?;
        Ok(entries)
    }
}

/// Keep this guard alive while the distribution listener is advertised.
/// Dropping it shuts down the registration TCP connection, releasing its lease.
#[must_use = "dropping the registration immediately removes its advertised node"]
#[derive(Debug)]
pub struct Registration {
    entry: DiscoveryEntry,
    stream: Option<TcpStream>,
}
impl Registration {
    pub fn entry(&self) -> &DiscoveryEntry { &self.entry }
    pub fn check_alive(&self) -> Result<bool, Error> {
        let Some(stream) = &self.stream else { return Ok(false); };
        match stream.peek(&mut [0u8; 1]) {
            Ok(0) => Ok(false),
            Ok(_) => Err(Error::Protocol("unexpected data on registration lease")),
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(true),
            Err(error) => Err(error.into()),
        }
    }
    pub fn close(mut self) -> Result<(), Error> {
        if let Some(stream) = self.stream.take() { stream.shutdown(Shutdown::Both)?; }
        Ok(())
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() { let _ = stream.shutdown(Shutdown::Both); }
    }
}

fn respond(stream: &mut TcpStream, operation: u8, body: Result<Vec<u8>, Status>) -> Result<(), Error> {
    let payload = match body {
        Ok(body) => { let mut payload = Vec::with_capacity(body.len() + 1); payload.push(0); payload.extend(body); payload }
        Err(status) => vec![status as u8],
    };
    write_frame(stream, operation | RESPONSE, &payload)
}
fn response(stream: &mut TcpStream, expected: u8) -> Result<Vec<u8>, Error> {
    decode_response(read_frame(stream)?, expected)
}
fn decode_response((operation, _flags, payload): (u8, u8, Vec<u8>), expected: u8) -> Result<Vec<u8>, Error> {
    if operation != (expected | RESPONSE) { return Err(Error::Protocol("response operation mismatch")); }
    let (&status, body) = payload.split_first().ok_or(Error::Protocol("missing response status"))?;
    if status == 0 { return Ok(body.to_vec()); }
    if !body.is_empty() { return Err(Error::Protocol("error response has trailing data")); }
    let status = match status {
        1 => Status::NotFound,
        2 => Status::AlreadyRegistered,
        3 => Status::Busy,
        4 => Status::InvalidRequest,
        5 => Status::Exhausted,
        6 => Status::Unauthorized,
        _ => return Err(Error::Protocol("unknown response status")),
    };
    Err(Error::Remote(status))
}
fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis().min(u128::from(u64::MAX)) as u64)
}
fn auth_message(
    operation: u8, body: &[u8], timestamp_ms: &[u8; AUTH_TIMESTAMP_BYTES], nonce: &[u8; AUTH_NONCE_BYTES],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(1 + body.len() + AUTH_TIMESTAMP_BYTES + AUTH_NONCE_BYTES);
    msg.push(operation);
    msg.extend_from_slice(body);
    msg.extend_from_slice(timestamp_ms);
    msg.extend_from_slice(nonce);
    msg
}
fn verify_request_auth<'a>(
    operation: u8, flags: u8, payload: &'a [u8], cookie: Option<&Cookie>, replay: &ShardedReplayCache,
) -> Result<&'a [u8], Status> {
    let has_hmac = (flags & FLAG_AUTH_HMAC) != 0;
    if (flags & !FLAG_AUTH_HMAC) != 0 {
        return Err(Status::InvalidRequest);
    }
    match (cookie, has_hmac) {
        (Some(cookie), true) => {
            if payload.len() < AUTH_TRAILER_BYTES {
                return Err(Status::Unauthorized);
            }
            let split = payload.len() - AUTH_TRAILER_BYTES;
            let body = &payload[..split];
            let ts_end = split + AUTH_TIMESTAMP_BYTES;
            let nonce_end = ts_end + AUTH_NONCE_BYTES;
            let ts_bytes: [u8; AUTH_TIMESTAMP_BYTES] = payload[split..ts_end]
                .try_into().map_err(|_| Status::Unauthorized)?;
            let nonce: [u8; AUTH_NONCE_BYTES] = payload[ts_end..nonce_end]
                .try_into().map_err(|_| Status::Unauthorized)?;
            let tag: [u8; AUTH_TAG_BYTES] = payload[nonce_end..]
                .try_into().map_err(|_| Status::Unauthorized)?;
            if !cookie.matches(AUTH_DOMAIN, &auth_message(operation, body, &ts_bytes, &nonce), &tag) {
                return Err(Status::Unauthorized);
            }
            let ts_ms = u64::from_be_bytes(ts_bytes);
            if now_unix_ms().abs_diff(ts_ms) > AUTH_MAX_CLOCK_SKEW_MS {
                return Err(Status::Unauthorized);
            }
            if !replay.check_and_record(nonce, Instant::now()) {
                return Err(Status::Unauthorized);
            }
            Ok(body)
        }
        (Some(_), false) => Err(Status::Unauthorized),
        (None, true) => {
            if payload.len() < AUTH_TRAILER_BYTES {
                return Err(Status::InvalidRequest);
            }
            Ok(&payload[..payload.len() - AUTH_TRAILER_BYTES])
        }
        (None, false) => Ok(payload),
    }
}
fn write_request_before(
    stream: &mut TcpStream, operation: u8, body: &[u8], cookie: Option<&Cookie>, deadline: Instant,
) -> Result<(), Error> {
    if let Some(cookie) = cookie {
        let ts_bytes = now_unix_ms().to_be_bytes();
        let mut nonce = [0u8; AUTH_NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|_| Error::Protocol("random nonce generation failed"))?;
        let tag = cookie.sign(AUTH_DOMAIN, &auth_message(operation, body, &ts_bytes, &nonce));
        let mut signed = Vec::with_capacity(body.len() + AUTH_TRAILER_BYTES);
        signed.extend_from_slice(body);
        signed.extend_from_slice(&ts_bytes);
        signed.extend_from_slice(&nonce);
        signed.extend_from_slice(&tag);
        write_frame_with_flags_before(stream, operation, FLAG_AUTH_HMAC, &signed, deadline)
    } else {
        write_frame_with_flags_before(stream, operation, 0, body, deadline)
    }
}
fn write_frame(stream: &mut TcpStream, operation: u8, payload: &[u8]) -> Result<(), Error> {
    let deadline = Instant::now() + stream.write_timeout()?.unwrap_or(DEFAULT_TIMEOUT);
    write_frame_with_flags_before(stream, operation, 0, payload, deadline)
}
fn write_frame_with_flags_before(
    stream: &mut TcpStream, operation: u8, flags: u8, payload: &[u8], deadline: Instant,
) -> Result<(), Error> {
    if payload.len() > MAX_FRAME_PAYLOAD { return Err(Error::Protocol("frame limit exceeded")); }
    let mut header = [0u8; HEADER_SIZE];
    header[..8].copy_from_slice(MAGIC);
    header[8..10].copy_from_slice(&VERSION.to_be_bytes());
    header[10] = operation;
    header[11] = flags;
    header[12..16].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    write_until(stream, &header, deadline)?;
    write_until(stream, payload, deadline)?;
    Ok(())
}
fn read_frame(stream: &mut TcpStream) -> Result<(u8, u8, Vec<u8>), Error> {
    let deadline = Instant::now() + stream.read_timeout()?.unwrap_or(DEFAULT_TIMEOUT);
    read_frame_before(stream, deadline)
}
fn read_frame_before(stream: &mut TcpStream, deadline: Instant) -> Result<(u8, u8, Vec<u8>), Error> {
    let mut header = [0u8; HEADER_SIZE];
    read_until(stream, &mut header, deadline)?;
    if &header[..8] != MAGIC || u16::from_be_bytes([header[8], header[9]]) != VERSION {
        return Err(Error::Protocol("unsupported magic or version"));
    }
    let flags = header[11];
    if (flags & !FLAG_AUTH_HMAC) != 0 { return Err(Error::Protocol("nonzero frame flags")); }
    if !matches!(header[10], REGISTER | LOOKUP | LIST | 0x81 | 0x82 | 0x83) {
        return Err(Error::Protocol("unknown frame operation"));
    }
    let length = u32::from_be_bytes(header[12..16].try_into().unwrap()) as usize;
    let limit = if (header[10] & RESPONSE) == 0 { MAX_REQUEST_PAYLOAD } else { MAX_FRAME_PAYLOAD };
    if length > limit { return Err(Error::Protocol("frame limit exceeded")); }
    let mut payload = Vec::new();
    let mut remaining_bytes = length;
    let mut chunk = [0u8; 8192];
    while remaining_bytes > 0 {
        let take = remaining_bytes.min(chunk.len());
        read_until(stream, &mut chunk[..take], deadline)?;
        payload.try_reserve(take).map_err(|_| Error::Protocol("frame allocation failed"))?;
        payload.extend_from_slice(&chunk[..take]);
        remaining_bytes -= take;
    }
    Ok((header[10], flags, payload))
}
fn remaining(deadline: Instant) -> Result<Duration, io::Error> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(io::Error::new(io::ErrorKind::TimedOut, "discovery frame deadline exceeded"))
    } else {
        Ok(remaining)
    }
}
// A whole frame shares one deadline: a peer cannot extend a request forever
// by delivering one byte just before each socket-level timeout.
fn read_until(stream: &mut TcpStream, mut bytes: &mut [u8], deadline: Instant) -> Result<(), Error> {
    while !bytes.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        match stream.read(bytes) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated discovery frame").into()),
            Ok(count) => { bytes = &mut bytes[count..]; }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
fn write_until(stream: &mut TcpStream, mut bytes: &[u8], deadline: Instant) -> Result<(), Error> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        match stream.write(bytes) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "closed discovery connection").into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
fn put_name(output: &mut Vec<u8>, name: &NodeName) -> Result<(), Error> {
    let name = name.as_str().as_bytes();
    if name.is_empty() || name.len() > MAX_NAME_BYTES { return Err(Error::InvalidIdentity); }
    output.extend_from_slice(&(name.len() as u16).to_be_bytes());
    output.extend_from_slice(name);
    Ok(())
}
fn put_identity(output: &mut Vec<u8>, identity: &NodeIdentity) -> Result<(), Error> {
    identity.validate().map_err(|_| Error::InvalidIdentity)?;
    put_name(output, &identity.name)?;
    output.extend_from_slice(&identity.id.0);
    output.extend_from_slice(&identity.incarnation.to_be_bytes());
    Ok(())
}
fn put_address(output: &mut Vec<u8>, address: SocketAddr) -> Result<(), Error> {
    validate_endpoint(address, false, false)?;
    match address.ip() {
        IpAddr::V4(ip) => { output.push(4); output.extend_from_slice(&ip.octets()); }
        IpAddr::V6(ip) => { output.push(6); output.extend_from_slice(&ip.octets()); }
    }
    output.extend_from_slice(&address.port().to_be_bytes());
    Ok(())
}
fn put_entry(output: &mut Vec<u8>, entry: &DiscoveryEntry) -> Result<(), Error> {
    put_identity(output, &entry.identity)?;
    put_address(output, entry.address)?;
    output.extend_from_slice(&entry.generation.to_be_bytes());
    Ok(())
}
struct Input<'a> { bytes: &'a [u8], position: usize }
impl<'a> Input<'a> {
    fn new(bytes: &'a [u8]) -> Self { Self { bytes, position: 0 } }
    fn bytes(&mut self, count: usize) -> Result<&'a [u8], Error> {
        let end = self.position.checked_add(count).ok_or(Error::Protocol("length overflow"))?;
        let bytes = self.bytes.get(self.position..end).ok_or(Error::Protocol("truncated payload"))?;
        self.position = end;
        Ok(bytes)
    }
    fn u16(&mut self) -> Result<u16, Error> { Ok(u16::from_be_bytes(self.bytes(2)?.try_into().unwrap())) }
    fn u64(&mut self) -> Result<u64, Error> { Ok(u64::from_be_bytes(self.bytes(8)?.try_into().unwrap())) }
    fn end(&self) -> Result<(), Error> {
        if self.position != self.bytes.len() { return Err(Error::Protocol("trailing payload")); }
        Ok(())
    }
    fn name(&mut self) -> Result<NodeName, Error> {
        let length = usize::from(self.u16()?);
        if length == 0 || length > MAX_NAME_BYTES { return Err(Error::Protocol("node name limit exceeded")); }
        let name = std::str::from_utf8(self.bytes(length)?).map_err(|_| Error::InvalidIdentity)?;
        NodeName::parse(name).map_err(|_| Error::InvalidIdentity)
    }
    fn identity(&mut self) -> Result<NodeIdentity, Error> {
        let name = self.name()?;
        let id = NodeId(self.bytes(16)?.try_into().unwrap());
        let incarnation = self.u64()?;
        NodeIdentity::new(name, id, incarnation).map_err(|_| Error::InvalidIdentity)
    }
    fn address(&mut self) -> Result<SocketAddr, Error> {
        let family = self.bytes(1)?[0];
        let ip = match family {
            4 => IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(self.bytes(4)?).unwrap())),
            6 => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(self.bytes(16)?).unwrap())),
            _ => return Err(Error::Protocol("unknown address family")),
        };
        let address = SocketAddr::new(ip, self.u16()?);
        validate_endpoint(address, false, false)?;
        Ok(address)
    }
    fn entry(&mut self) -> Result<DiscoveryEntry, Error> {
        let identity = self.identity()?;
        let address = self.address()?;
        let generation = self.u64()?;
        if generation == 0 { return Err(Error::Protocol("zero lease generation")); }
        Ok(DiscoveryEntry { identity, address, generation })
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[test]
    fn discovery_cookie_rejects_unauthenticated_and_wrong_cookie_and_accepts_valid() {
        let secret = Cookie::new(b"0123456789abcdef-discovery-secret").unwrap();
        let wrong = Cookie::new(b"fedcba9876543210-wrong-secret-xx").unwrap();
        let server = DiscoveryServer::bind(DiscoveryConfig {
            cookie: Some(secret.clone()),
            io_timeout: Duration::from_secs(2),
            ..DiscoveryConfig::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        thread::spawn(move || { let _ = server.run(); });

        let id = NodeIdentity::fresh(NodeName::parse("alpha@127.0.0.1").unwrap()).unwrap();
        let endpoint = SocketAddr::from((Ipv4Addr::LOCALHOST, 45999));

        // 1. Unauthenticated client is rejected on REGISTER, LOOKUP, and LIST.
        let unauth = DiscoveryClient::with_timeout(addr, Duration::from_secs(2)).unwrap();
        assert!(matches!(unauth.register(id.clone(), endpoint), Err(Error::Remote(Status::Unauthorized))));
        assert!(matches!(unauth.lookup(&id.name), Err(Error::Remote(Status::Unauthorized))));
        assert!(matches!(unauth.list(10), Err(Error::Remote(Status::Unauthorized))));

        // 2. Wrong cookie is rejected.
        let bad = unauth.clone().with_cookie(Some(wrong));
        assert!(matches!(bad.register(id.clone(), endpoint), Err(Error::Remote(Status::Unauthorized))));
        assert!(matches!(bad.lookup(&id.name), Err(Error::Remote(Status::Unauthorized))));
        assert!(matches!(bad.list(10), Err(Error::Remote(Status::Unauthorized))));

        // 3. Matching cookie succeeds on REGISTER, LOOKUP, and LIST.
        let good = unauth.with_cookie(Some(secret));
        let reg = good.register(id.clone(), endpoint).unwrap();
        let found = good.lookup(&id.name).unwrap().expect("registered node should be found");
        assert_eq!(found.address, endpoint);
        let listed = good.list(10).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].identity.name, id.name);
        reg.close().unwrap();
    }

    #[test]
    fn unauthenticated_discovery_server_accepts_signed_client_for_compatibility() {
        let secret = Cookie::new(b"0123456789abcdef-discovery-secret").unwrap();
        let server = DiscoveryServer::bind(DiscoveryConfig {
            cookie: None,
            io_timeout: Duration::from_secs(2),
            ..DiscoveryConfig::default()
        }).unwrap();
        let addr = server.local_addr().unwrap();
        thread::spawn(move || { let _ = server.run(); });

        let id = NodeIdentity::fresh(NodeName::parse("beta@127.0.0.1").unwrap()).unwrap();
        let endpoint = SocketAddr::from((Ipv4Addr::LOCALHOST, 45998));
        let client = DiscoveryClient::with_timeout(addr, Duration::from_secs(2))
            .unwrap()
            .with_cookie(Some(secret));
        let reg = client.register(id.clone(), endpoint).unwrap();
        assert!(client.lookup(&id.name).unwrap().is_some());
        assert_eq!(client.list(10).unwrap().len(), 1);
        reg.close().unwrap();
    }

    #[test]
    fn discovery_cookie_rejects_replayed_and_expired_signed_frames() {
        let cookie = Cookie::new(b"discovery-replay-secret-2026").unwrap();
        let replay = ShardedReplayCache::new();
        let body = b"";
        let now_ts = now_unix_ms().to_be_bytes();
        let nonce = [0x42u8; AUTH_NONCE_BYTES];
        let tag = cookie.sign(AUTH_DOMAIN, &auth_message(LIST, body, &now_ts, &nonce));
        let mut signed = Vec::new();
        signed.extend_from_slice(body);
        signed.extend_from_slice(&now_ts);
        signed.extend_from_slice(&nonce);
        signed.extend_from_slice(&tag);

        // First delivery succeeds.
        assert_eq!(verify_request_auth(LIST, FLAG_AUTH_HMAC, &signed, Some(&cookie), &replay), Ok(&[][..]));
        // Exact replay is rejected.
        assert_eq!(verify_request_auth(LIST, FLAG_AUTH_HMAC, &signed, Some(&cookie), &replay), Err(Status::Unauthorized));

        // Expired timestamp (> 30s old) with a fresh nonce is rejected.
        let stale_ts = now_unix_ms().saturating_sub(AUTH_MAX_CLOCK_SKEW_MS + 5_000).to_be_bytes();
        let nonce2 = [0x99u8; AUTH_NONCE_BYTES];
        let tag2 = cookie.sign(AUTH_DOMAIN, &auth_message(LIST, body, &stale_ts, &nonce2));
        let mut stale = Vec::new();
        stale.extend_from_slice(body);
        stale.extend_from_slice(&stale_ts);
        stale.extend_from_slice(&nonce2);
        stale.extend_from_slice(&tag2);
        assert_eq!(verify_request_auth(LIST, FLAG_AUTH_HMAC, &stale, Some(&cookie), &replay), Err(Status::Unauthorized));
    }
}
