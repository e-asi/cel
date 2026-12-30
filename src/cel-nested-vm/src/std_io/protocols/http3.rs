//! Bounded HTTP/3 requests over authenticated QUIC connections.
use super::{http_fields, Context, Value};
use bytes::{Buf, Bytes};
use celc_mir::sum_layout::SharedBytes;
use h3::error::Code;
use http::{Method, Request, Response, Uri};
use quinn::{
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    Connection, Endpoint, TransportConfig, VarInt,
};
use std::{
    collections::VecDeque,
    fmt::Display,
    future::{poll_fn, Future},
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context as TaskContext, Poll, Waker},
};
use tokio::{sync::Notify, task::JoinHandle};

const MAX_FIELDS: u64 = 256 * 1024;
const MAX_STREAMS: u32 = 4096;
type Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type SendHalf = h3::server::RequestStream<h3_quinn::SendStream<Bytes>, Bytes>;
type RecvHalf = h3::server::RequestStream<h3_quinn::RecvStream, Bytes>;
type Result<T> = std::result::Result<T, String>;

fn error(e: impl Display) -> String {
    e.to_string()
}

struct H3BodyBuf {
    first: Option<Bytes>,
    pooled: Option<Arc<Vec<u8>>>,
    plain: Vec<u8>,
    hint: usize,
}

impl H3BodyBuf {
    fn new() -> Self {
        Self {
            first: None,
            pooled: None,
            plain: Vec::new(),
            hint: 0,
        }
    }

    fn with_hint(prealloc: usize) -> Self {
        Self {
            first: None,
            pooled: None,
            plain: Vec::new(),
            hint: prealloc,
        }
    }

    fn len(&self) -> usize {
        if let Some(p) = self.pooled.as_ref() {
            p.len()
        } else if let Some(f) = self.first.as_ref() {
            f.len()
        } else {
            self.plain.len()
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn reserve_hint(&mut self, prealloc: usize) {
        if self.is_empty() && prealloc > 0 {
            self.hint = prealloc;
        }
    }

    fn append(&mut self, mut chunk: impl Buf, limit: usize) -> Result<()> {
        let rem = chunk.remaining();
        if rem == 0 {
            return Ok(());
        }
        let cur_len = self.len();
        if rem > limit.saturating_sub(cur_len) {
            return Err("HTTP/3 body exceeds byte limit".into());
        }
        if cur_len == 0 && self.pooled.is_none() && chunk.chunk().len() == rem {
            self.first = Some(chunk.copy_to_bytes(rem));
            return Ok(());
        }
        let next_total = cur_len.saturating_add(rem);
        let desired_cap = self.hint.max(next_total).min(limit);
        if self.pooled.is_none() && (16_384..=4 * 1024 * 1024).contains(&desired_cap) {
            let mut large = SharedBytes::take_large_buf(desired_cap.max(65_536.min(limit)));
            let buf = Arc::get_mut(&mut large).unwrap();
            if let Some(f) = self.first.take() {
                buf.extend_from_slice(&f);
            } else if !self.plain.is_empty() {
                buf.extend_from_slice(&self.plain);
                self.plain = Vec::new();
            }
            self.pooled = Some(large);
        } else if self.pooled.is_none() {
            if let Some(f) = self.first.take() {
                self.plain.reserve(desired_cap);
                self.plain.extend_from_slice(&f);
            } else {
                self.plain.reserve(rem);
            }
        }
        let target: &mut Vec<u8> = if let Some(p) = self.pooled.as_mut() {
            Arc::get_mut(p).unwrap()
        } else {
            &mut self.plain
        };
        while chunk.has_remaining() {
            let bytes = chunk.chunk();
            target.extend_from_slice(bytes);
            chunk.advance(bytes.len());
        }
        Ok(())
    }

    fn into_shared(self) -> SharedBytes {
        if let Some(p) = self.pooled {
            SharedBytes::from_large_pooled(p)
        } else if let Some(b) = self.first {
            SharedBytes::from_owner(b)
        } else if self.plain.is_empty() {
            SharedBytes::new()
        } else {
            SharedBytes::from_vec(self.plain)
        }
    }
}

const MAX_QUIC_UDP_PAYLOAD: u16 = 6_528;

fn endpoint_cfg() -> quinn::EndpointConfig {
    let mut cfg = quinn::EndpointConfig::default();
    let _ = cfg.max_udp_payload_size(MAX_QUIC_UDP_PAYLOAD);
    cfg
}

fn transport() -> Arc<TransportConfig> {
    static CFG: std::sync::OnceLock<Arc<TransportConfig>> = std::sync::OnceLock::new();
    Arc::clone(CFG.get_or_init(|| {
        let eff_rcv = cel_net::sockets::bind_quic_client_udp_socket(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map(|s| cel_net::sockets::udp_effective_rcvbuf_bytes(&s))
            .unwrap_or(212_992);
        let conn_rwnd = ((eff_rcv * 2) / 3).clamp(136 * 1024, 16 * 1024 * 1024) as u32;
        let stream_rwnd = conn_rwnd;
        let send_wnd = (u64::from(conn_rwnd) * 2).max(512 * 1024);
        let init_cwnd = (eff_rcv / 2).clamp(128 * 1024, 512 * 1024) as u64;

        let mut mtu = quinn::MtuDiscoveryConfig::default();
        mtu.upper_bound(MAX_QUIC_UDP_PAYLOAD);
        let mut cubic = quinn::congestion::CubicConfig::default();
        cubic.initial_window(init_cwnd);
        let mut transport = TransportConfig::default();
        transport
            .max_concurrent_bidi_streams(MAX_STREAMS.into())
            .max_concurrent_uni_streams(32u32.into())
            .stream_receive_window(stream_rwnd.into())
            .receive_window(conn_rwnd.into())
            .send_window(send_wnd)
            .initial_rtt(std::time::Duration::from_millis(5))
            .mtu_discovery_config(Some(mtu))
            .congestion_controller_factory(Arc::new(cubic))
            .datagram_receive_buffer_size(None)
            .datagram_send_buffer_size(0);
        Arc::new(transport)
    }))
}

struct Listener(Endpoint);
impl Drop for Listener {
    fn drop(&mut self) {
        // Accepted connections share this UDP endpoint and keep running.
        self.0.set_server_config(None);
    }
}

fn listen(address: SocketAddr, cert: &str, key: &str) -> Result<Listener> {
    let mut tls = cel_tls::server_config(cert.as_bytes(), key.as_bytes())?;
    Arc::make_mut(&mut tls).alpn_protocols = vec![b"h3".to_vec()];
    let crypto = QuicServerConfig::try_from(tls).map_err(error)?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(transport())
        .max_incoming(4096)
        .incoming_buffer_size_total(64 * 1024 * 1024);
    let qrt = quinn::default_runtime().ok_or_else(|| "no QUIC Tokio runtime".to_owned())?;
    let sock = cel_net::sockets::bind_quic_client_udp_socket(address).map_err(error)?;
    Ok(Listener(
        Endpoint::new(endpoint_cfg(), Some(cfg), sock, qrt).map_err(error)?,
    ))
}

/// Closing a session stops its control-stream driver and its children on the wire.
struct Driver {
    connection: Connection,
    task: JoinHandle<()>,
}
impl Drop for Driver {
    fn drop(&mut self) {
        self.connection
            .close(VarInt::from_u32(0x100), b"session closed");
        self.task.abort();
    }
}

struct ClientInFlight {
    waiter: super::ProtoWaiter,
    cx: Context,
    fut: Pin<Box<dyn Future<Output = Result<Value>> + Send>>,
}

struct ClientInboxState {
    pending: Vec<ClientInFlight>,
    closed: bool,
}

struct ClientInbox {
    state: std::sync::Mutex<ClientInboxState>,
    notify: Notify,
}

struct Client {
    sender: Sender,
    inbox: Arc<ClientInbox>,
    _driver: Driver,
    _endpoint: Endpoint,
}

async fn connect(
    address: SocketAddr,
    server_name: &str,
    ca: &str,
    mut tick_rx: Option<tokio::sync::watch::Receiver<u64>>,
) -> Result<Client> {
    let mut tls = if ca.is_empty() {
        cel_tls::client_config_public()?
    } else {
        cel_tls::client_config_with_ca(ca.as_bytes())?
    };
    Arc::make_mut(&mut tls).alpn_protocols = vec![b"h3".to_vec()];
    let crypto = QuicClientConfig::try_from(tls).map_err(error)?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(transport());
    let bind_addr = if address.is_ipv4() {
        SocketAddr::from(([0; 4], 0))
    } else {
        SocketAddr::from(([0; 8], 0))
    };
    let qrt = quinn::default_runtime().ok_or_else(|| "no QUIC Tokio runtime".to_owned())?;
    let sock = cel_net::sockets::bind_quic_client_udp_socket(bind_addr).map_err(error)?;
    let endpoint = Endpoint::new(endpoint_cfg(), None, sock, qrt).map_err(error)?;
    let connection = endpoint
        .connect_with(cfg, address, server_name)
        .map_err(error)?
        .await
        .map_err(error)?;
    let (mut driver, sender) = h3::client::builder()
        .max_field_section_size(MAX_FIELDS)
        .build(h3_quinn::Connection::new(connection.clone()))
        .await
        .map_err(error)?;
    let inbox = Arc::new(ClientInbox {
        state: std::sync::Mutex::new(ClientInboxState {
            pending: Vec::new(),
            closed: false,
        }),
        notify: Notify::new(),
    });
    let inbox_drv = Arc::clone(&inbox);
    let conn_drv = connection.clone();
    let task = tokio::spawn(async move {
        let mut in_flight: Vec<ClientInFlight> = Vec::new();
        let wait_idle = driver.wait_idle();
        tokio::pin!(wait_idle);
        let mut idle_done = false;
        type TickFut = Pin<Box<dyn Future<Output = Option<tokio::sync::watch::Receiver<u64>>> + Send>>;
        let mut tick_fut: Option<TickFut> = tick_rx.take().map(|mut rx| {
            Box::pin(async move { rx.changed().await.ok().map(|()| rx) }) as _
        });
        let notify_fut = inbox_drv.notify.notified();
        tokio::pin!(notify_fut);
        let mut notify_armed = false;

        poll_fn(|tcx| {
            loop {
                if !idle_done && wait_idle.as_mut().poll(tcx).is_ready() {
                    idle_done = true;
                    if conn_drv.close_reason().is_some() {
                        return Poll::Ready(());
                    }
                }
                {
                    let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard.pending.is_empty() {
                        in_flight.append(&mut guard.pending);
                    }
                }
                let mut i = 0;
                while i < in_flight.len() {
                    match in_flight[i].fut.as_mut().poll(tcx) {
                        Poll::Ready(res) => {
                            let req = in_flight.swap_remove(i);
                            req.waiter.finish(res, Some(req.cx));
                        }
                        Poll::Pending => {
                            i += 1;
                        }
                    }
                }
                if let Some(fut) = tick_fut.as_mut() {
                    if let Poll::Ready(next_rx) = fut.as_mut().poll(tcx) {
                        tick_fut = next_rx.map(|mut rx| {
                            Box::pin(async move { rx.changed().await.ok().map(|()| rx) }) as _
                        });
                        if !in_flight.is_empty() {
                            let now = std::time::Instant::now();
                            let mut j = 0;
                            while j < in_flight.len() {
                                if !in_flight[j].waiter.is_live(now) {
                                    let req = in_flight.swap_remove(j);
                                    req.waiter.finish_expired(Some(req.cx));
                                } else {
                                    j += 1;
                                }
                            }
                        }
                    }
                }
                if !notify_armed {
                    notify_fut.set(inbox_drv.notify.notified());
                    notify_armed = true;
                }
                if notify_fut.as_mut().poll(tcx).is_ready() {
                    notify_armed = false;
                    continue;
                }
                let has_more = !inbox_drv
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending
                    .is_empty();
                if has_more {
                    continue;
                }
                return Poll::Pending;
            }
        })
        .await;

        let mut all = std::mem::take(&mut in_flight);
        {
            let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            all.append(&mut guard.pending);
        }
        for req in all {
            req.waiter.finish_closed("HTTP/3 session closed", Some(req.cx));
        }
    });
    Ok(Client {
        sender,
        inbox,
        _driver: Driver { connection, task },
        _endpoint: endpoint,
    })
}

type PendingResolve = Pin<
    Box<
        dyn Future<
                Output = std::result::Result<
                    (Request<()>, h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>),
                    h3::error::StreamError,
                >,
            > + Send,
    >,
>;

struct AcceptWaiter {
    waiter: super::ProtoWaiter,
    cx: Context,
}

struct ServerInboxState {
    queue: VecDeque<Result<Incoming>>,
    waiters: VecDeque<AcceptWaiter>,
    closed: bool,
}

struct ServerInbox {
    state: std::sync::Mutex<ServerInboxState>,
    notify: Notify,
}

struct Server {
    inbox: Arc<ServerInbox>,
    _driver: Driver,
}

fn deliver_incoming(inbox: &ServerInbox, item: Result<Incoming>) {
    let mut expired = Vec::new();
    let mut chosen: Option<AcceptWaiter> = None;
    let mut queued = false;
    let mut item_slot = Some(item);
    {
        let mut guard = inbox.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        while let Some(w) = guard.waiters.pop_front() {
            if w.waiter.is_live(now) {
                chosen = Some(w);
                break;
            }
            expired.push(w);
        }
        if chosen.is_none() {
            if let Some(it) = item_slot.take() {
                guard.queue.push_back(it);
                queued = true;
            }
        }
    }
    for waiter in expired {
        waiter.waiter.finish_expired(Some(waiter.cx));
    }
    if let Some(mut waiter) = chosen {
        let it = item_slot.take().unwrap();
        let res = match it {
            Ok(incoming) => waiter.cx.insert_transient(incoming),
            Err(e) => Err(e),
        };
        waiter.waiter.finish(res, Some(waiter.cx));
    } else if queued {
        inbox.notify.notify_one();
    }
}

async fn accept(
    listener: &Listener,
    mut tick_rx: Option<tokio::sync::watch::Receiver<u64>>,
) -> Result<Server> {
    let incoming = listener.0.accept().await.ok_or("HTTP/3 listener closed")?;
    let connection = incoming.await.map_err(error)?;
    let mut server = h3::server::builder()
        .max_field_section_size(MAX_FIELDS)
        .build(h3_quinn::Connection::new(connection.clone()))
        .await
        .map_err(error)?;
    let inbox = Arc::new(ServerInbox {
        state: std::sync::Mutex::new(ServerInboxState {
            queue: VecDeque::with_capacity(16),
            waiters: VecDeque::new(),
            closed: false,
        }),
        notify: Notify::new(),
    });
    let inbox_drv = Arc::clone(&inbox);
    let transport = connection.clone();
    let task = tokio::spawn(async move {
        let mut resolving: futures_util::stream::FuturesUnordered<PendingResolve> =
            futures_util::stream::FuturesUnordered::new();
        let mut accept_done = false;

        // O(1) wakeup-driven polling loop using FuturesUnordered + h3::server::Connection::accept().
        loop {
            if accept_done && resolving.is_empty() {
                break;
            }
            let next_accept = async {
                if accept_done {
                    std::future::pending().await
                } else {
                    server.accept().await
                }
            };
            let next_resolve = async {
                if resolving.is_empty() {
                    std::future::pending().await
                } else {
                    use futures_util::StreamExt;
                    match resolving.next().await {
                        Some(res) => res,
                        None => std::future::pending().await,
                    }
                }
            };
            let next_tick = async {
                if let Some(rx) = tick_rx.as_mut() {
                    let _ = rx.changed().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                res = next_resolve => {
                    match res {
                        Ok((head, stream)) => deliver_incoming(&inbox_drv, Ok(Incoming::from_resolved(head, stream))),
                        Err(e) => deliver_incoming(&inbox_drv, Err(error(e))),
                    }
                }
                accepted = next_accept => {
                    match accepted {
                        Ok(Some(resolver)) => {
                            let pending_count = {
                                let guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.queue.len() + resolving.len()
                            };
                            if pending_count >= MAX_STREAMS as usize {
                                let overload = VarInt::try_from(Code::H3_EXCESSIVE_LOAD.value())
                                    .expect("valid QUIC code");
                                transport.close(overload, b"request queue full");
                                resolving.clear();
                                break;
                            }
                            resolving.push(Box::pin(resolver.resolve_request()));
                        }
                        Ok(None) => {
                            accept_done = true;
                        }
                        Err(e) => {
                            deliver_incoming(&inbox_drv, Err(error(e)));
                            accept_done = true;
                        }
                    }
                }
                _ = next_tick => {
                    let expired = {
                        let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.waiters.is_empty() {
                            Vec::new()
                        } else {
                            let now = std::time::Instant::now();
                            let mut dead = Vec::new();
                            let mut keep = VecDeque::with_capacity(guard.waiters.len());
                            while let Some(w) = guard.waiters.pop_front() {
                                if w.waiter.is_live(now) {
                                    keep.push_back(w);
                                } else {
                                    dead.push(w);
                                }
                            }
                            guard.waiters = keep;
                            dead
                        }
                    };
                    for waiter in expired {
                        waiter.waiter.finish_expired(Some(waiter.cx));
                    }
                }
            }
        }
        let remaining = {
            let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.closed = true;
            std::mem::take(&mut guard.waiters)
        };
        inbox_drv.notify.notify_waiters();
        for waiter in remaining {
            waiter
                .waiter
                .finish_closed("HTTP/3 session closed", Some(waiter.cx));
        }
    });
    Ok(Server {
        inbox,
        _driver: Driver { connection, task },
    })
}

/// Dropping a Quinn send stream can implicitly finish it. Reset an incomplete
/// HTTP message explicitly when its operation is cancelled or fails.
struct SendGuard<S> {
    stream: S,
    reset: fn(&mut S, Code),
    finished: bool,
}
impl<S> SendGuard<S> {
    fn new(stream: S, reset: fn(&mut S, Code)) -> Self {
        Self {
            stream,
            reset,
            finished: false,
        }
    }
}
impl<S> Drop for SendGuard<S> {
    fn drop(&mut self) {
        if !self.finished {
            (self.reset)(&mut self.stream, Code::H3_REQUEST_CANCELLED);
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum WriterState {
    Ready(SendGuard<SendHalf>),
    InFlight(Pin<Box<dyn Future<Output = Result<()>> + Send>>),
    Done,
}

struct Incoming {
    method: Method,
    reader: std::sync::Mutex<Option<(Request<()>, RecvHalf, H3BodyBuf)>>,
    writer: std::sync::Mutex<WriterState>,
}

impl Incoming {
    fn from_resolved(
        head: Request<()>,
        stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    ) -> Self {
        let (send, recv) = stream.split();
        Self {
            method: head.method().clone(),
            reader: std::sync::Mutex::new(Some((head, recv, H3BodyBuf::new()))),
            writer: std::sync::Mutex::new(WriterState::Ready(SendGuard::new(
                send,
                SendHalf::stop_stream,
            ))),
        }
    }
}

fn try_next_request_sync(server: &Server) -> Option<Result<Incoming>> {
    let mut guard = server.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(item) = guard.queue.pop_front() {
        return Some(item);
    }
    if guard.closed {
        return Some(Err("HTTP/3 session closed".into()));
    }
    None
}

async fn next_request(server: &Server) -> Result<Incoming> {
    loop {
        let notified = server.inbox.notify.notified();
        {
            let mut guard = server.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(item) = guard.queue.pop_front() {
                return item;
            }
            if guard.closed {
                return Err("HTTP/3 session closed".into());
            }
        }
        notified.await;
    }
}

pub(super) fn try_park_accept_waiter(
    mut cx: Context,
    args: &[Value],
    waiter: super::ProtoWaiter,
) -> std::result::Result<super::ParkOutcome, ()> {
    let [Value::U64(id)] = args else {
        return Err(());
    };
    let Ok(server) = cx.get::<Server>(*id) else {
        return Err(());
    };
    let mut guard = server.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(item) = guard.queue.pop_front() {
        drop(guard);
        let res = match item {
            Ok(incoming) => cx.insert_transient(incoming),
            Err(e) => Err(e),
        };
        if res.is_ok() {
            cx.publish();
        }
        return Ok(super::ParkOutcome::Immediate(res));
    }
    if guard.closed {
        drop(guard);
        return Ok(super::ParkOutcome::Immediate(Err(
            "HTTP/3 session closed".into(),
        )));
    }
    guard.waiters.push_back(AcceptWaiter { waiter, cx });
    Ok(super::ParkOutcome::Parked)
}

#[allow(clippy::result_large_err)]
pub(super) fn try_park_accept(
    mut cx: Context,
    args: &[Value],
    hub: Arc<super::ProtocolHub>,
    shared: Arc<super::Shared>,
    job: super::Job,
    active: super::ActiveOpGuard,
) -> std::result::Result<(), (Context, super::Job)> {
    if !job.unbounded_accept
        && job.deadline < std::time::Instant::now() + std::time::Duration::from_millis(60)
    {
        return Err((cx, job));
    }
    let [Value::U64(id)] = args else {
        return Err((cx, job));
    };
    let Ok(server) = cx.get::<Server>(*id) else {
        return Err((cx, job));
    };
    let mut guard = server.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(item) = guard.queue.pop_front() {
        drop(guard);
        let res = match item {
            Ok(incoming) => cx.insert_transient(incoming),
            Err(e) => Err(e),
        };
        hub.finish_job(job, res, Some(cx));
        return Ok(());
    }
    if guard.closed {
        drop(guard);
        hub.finish_job(job, Err("HTTP/3 session closed".into()), None);
        return Ok(());
    }
    guard.waiters.push_back(AcceptWaiter {
        waiter: super::ProtoWaiter::Job {
            hub,
            shared,
            job,
            _active: active,
        },
        cx,
    });
    Ok(())
}

pub(super) fn try_park_request_waiter_ref(
    cx: Context,
    args: &[Value],
    waiter: super::ProtoWaiter,
) -> std::result::Result<super::ParkOutcome, ()> {
    let [Value::U64(id), Value::Text(method), Value::Text(uri), fields, Value::Bytes(body)] = args
    else {
        return Err(());
    };
    let Ok(client) = cx.get::<Client>(*id) else {
        return Err(());
    };
    let limit = cx.limit();
    let prep = (|| -> Result<(Request<()>, Bytes)> {
        let uri: Uri = uri.parse().map_err(error)?;
        if uri.scheme_str() != Some("https") || uri.authority().is_none() {
            return Err("HTTP/3 requires an absolute https URI".into());
        }
        let mut head = Request::builder()
            .method(method.as_str())
            .uri(uri)
            .body(())
            .map_err(error)?;
        *head.headers_mut() = http_fields::headers_ref(fields)?;
        if body.len() > limit {
            return Err("HTTP/3 body exceeds byte limit".into());
        }
        http_fields::check_body(head.headers(), body.len(), None)?;
        let payload = if body.is_empty() {
            Bytes::new()
        } else {
            Bytes::from_owner(body.clone())
        };
        Ok((head, payload))
    })();
    let (head, body_bytes) = match prep {
        Ok(v) => v,
        Err(e) => return Ok(super::ParkOutcome::Immediate(Err(e))),
    };
    let mut fut: Pin<Box<dyn Future<Output = Result<Value>> + Send>> =
        Box::pin(exchange_owned(client.sender.clone(), head, body_bytes, limit));
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    if let Poll::Ready(res) = fut.as_mut().poll(&mut tcx) {
        return Ok(super::ParkOutcome::Immediate(res));
    }
    let mut guard = client.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed {
        drop(guard);
        return Ok(super::ParkOutcome::Immediate(Err(
            "HTTP/3 session closed".into(),
        )));
    }
    guard.pending.push(ClientInFlight { waiter, cx, fut });
    drop(guard);
    client.inbox.notify.notify_one();
    Ok(super::ParkOutcome::Parked)
}

#[allow(clippy::result_large_err)]
pub(super) fn try_park_request(
    cx: Context,
    args: Vec<Value>,
    hub: Arc<super::ProtocolHub>,
    shared: Arc<super::Shared>,
    job: super::Job,
    active: super::ActiveOpGuard,
) -> std::result::Result<(), (Context, Vec<Value>, super::Job)> {
    if !job.unbounded_accept
        && job.deadline < std::time::Instant::now() + std::time::Duration::from_millis(60)
    {
        return Err((cx, args, job));
    }
    let [Value::U64(id), Value::Text(_), Value::Text(_), _, Value::Bytes(_)] = args.as_slice()
    else {
        return Err((cx, args, job));
    };
    let client_id = *id;
    let Ok(client) = cx.get::<Client>(client_id) else {
        return Err((cx, args, job));
    };
    let Ok([_, Value::Text(method), Value::Text(uri), fields, Value::Bytes(body)]) =
        <[Value; 5]>::try_from(args)
    else {
        unreachable!()
    };
    let limit = cx.limit();
    let prep = (|| -> Result<(Request<()>, Bytes)> {
        let uri: Uri = uri.parse().map_err(error)?;
        if uri.scheme_str() != Some("https") || uri.authority().is_none() {
            return Err("HTTP/3 requires an absolute https URI".into());
        }
        let mut head = Request::builder()
            .method(method.as_str())
            .uri(uri)
            .body(())
            .map_err(error)?;
        *head.headers_mut() = http_fields::headers(fields)?;
        if body.len() > limit {
            return Err("HTTP/3 body exceeds byte limit".into());
        }
        http_fields::check_body(head.headers(), body.len(), None)?;
        Ok((head, Bytes::from_owner(body)))
    })();
    let (head, body_bytes) = match prep {
        Ok(v) => v,
        Err(e) => {
            hub.finish_job(job, Err(e), Some(cx));
            return Ok(());
        }
    };
    let mut fut: Pin<Box<dyn Future<Output = Result<Value>> + Send>> =
        Box::pin(exchange_owned(client.sender.clone(), head, body_bytes, limit));
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    if let Poll::Ready(res) = fut.as_mut().poll(&mut tcx) {
        hub.finish_job(job, res, Some(cx));
        return Ok(());
    }
    let mut guard = client.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed {
        drop(guard);
        drop(cx);
        hub.finish_job(job, Err("HTTP/3 session closed".into()), None);
        return Ok(());
    }
    guard.pending.push(ClientInFlight {
        waiter: super::ProtoWaiter::Job {
            hub,
            shared,
            job,
            _active: active,
        },
        cx,
        fut,
    });
    drop(guard);
    client.inbox.notify.notify_one();
    Ok(())
}

fn try_read_request_sync(incoming: &Incoming, limit: usize) -> Option<Result<Value>> {
    let mut guard = incoming.reader.lock().unwrap_or_else(|e| e.into_inner());
    let Some((head, mut recv, mut body)) = guard.take() else {
        return Some(Err("HTTP/3 request already read".into()));
    };
    if body.is_empty() {
        let prealloc = http_fields::content_length_hint(head.headers())
            .unwrap_or(0)
            .min(limit)
            .min(4 * 1024 * 1024);
        body.reserve_hint(prealloc);
    }
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    loop {
        match recv.poll_recv_data(&mut tcx) {
            Poll::Ready(Ok(Some(chunk))) => {
                if let Err(err) = body.append(chunk, limit) {
                    recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
                    return Some(Err(err));
                }
            }
            Poll::Ready(Ok(None)) => break,
            Poll::Ready(Err(e)) => return Some(Err(error(e))),
            Poll::Pending => {
                *guard = Some((head, recv, body));
                return None;
            }
        }
    }
    match recv.poll_recv_trailers(&mut tcx) {
        Poll::Ready(Ok(_)) => {
            drop(guard);
            let shared = body.into_shared();
            if let Err(err) = http_fields::check_body(head.headers(), shared.len(), None) {
                return Some(Err(err));
            }
            Some(Ok(http_fields::request(
                head.method(),
                head.uri(),
                head.headers(),
                shared,
            )))
        }
        Poll::Ready(Err(e)) => Some(Err(error(e))),
        Poll::Pending => {
            *guard = Some((head, recv, body));
            None
        }
    }
}

async fn read_request(incoming: &Incoming, limit: usize) -> Result<Value> {
    let (head, mut recv, mut body) = incoming
        .reader
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or("HTTP/3 request already read")?;
    if body.is_empty() {
        let prealloc = http_fields::content_length_hint(head.headers())
            .unwrap_or(0)
            .min(limit)
            .min(4 * 1024 * 1024);
        body.reserve_hint(prealloc);
    }
    while let Some(chunk) = recv.recv_data().await.map_err(error)? {
        if let Err(err) = body.append(chunk, limit) {
            recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
            return Err(err);
        }
    }
    recv.recv_trailers().await.map_err(error)?;
    let shared = body.into_shared();
    http_fields::check_body(head.headers(), shared.len(), None)?;
    Ok(http_fields::request(
        head.method(),
        head.uri(),
        head.headers(),
        shared,
    ))
}

async fn finish_respond(
    mut writer: SendGuard<SendHalf>,
    head: Response<()>,
    body: Bytes,
) -> Result<()> {
    let stream = &mut writer.stream;
    stream.send_response(head).await.map_err(error)?;
    if !body.is_empty() {
        stream.send_data(body).await.map_err(error)?;
    }
    stream.finish().await.map_err(error)?;
    writer.finished = true;
    Ok(())
}

fn try_respond_sync(incoming: &Incoming, head: Response<()>, body: Bytes) -> Option<Result<()>> {
    let mut guard = incoming.writer.lock().unwrap_or_else(|e| e.into_inner());
    let state = std::mem::replace(&mut *guard, WriterState::Done);
    let mut fut = match state {
        WriterState::Ready(writer) => Box::pin(finish_respond(writer, head, body)),
        WriterState::InFlight(f) => f,
        WriterState::Done => return Some(Err("HTTP/3 request already answered".into())),
    };
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    match fut.as_mut().poll(&mut tcx) {
        Poll::Ready(res) => {
            drop(guard);
            if res.is_ok() {
                if let Some((_, mut unread, _)) =
                    incoming.reader.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    unread.stop_sending(Code::H3_NO_ERROR);
                }
            }
            Some(res)
        }
        Poll::Pending => {
            *guard = WriterState::InFlight(fut);
            None
        }
    }
}

async fn respond(incoming: &Incoming, head: Response<()>, body: Bytes) -> Result<()> {
    let state = {
        let mut guard = incoming.writer.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, WriterState::Done)
    };
    match state {
        WriterState::Ready(writer) => finish_respond(writer, head, body).await?,
        WriterState::InFlight(fut) => fut.await?,
        WriterState::Done => return Err("HTTP/3 request already answered".into()),
    }
    if let Some((_, mut unread, _)) = incoming.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
        // A final response can complete before a large request has been uploaded.
        unread.stop_sending(Code::H3_NO_ERROR);
    }
    Ok(())
}

async fn exchange_owned(
    mut sender: Sender,
    head: Request<()>,
    body: Bytes,
    limit: usize,
) -> Result<Value> {
    if body.len() > limit {
        return Err("HTTP/3 body exceeds byte limit".into());
    }
    http_fields::check_body(head.headers(), body.len(), None)?;
    let method = head.method().clone();
    let stream = sender.send_request(head).await.map_err(error)?;
    let (send, mut recv) = stream.split();
    let mut sender = SendGuard::new(send, h3::client::RequestStream::stop_stream);
    let empty_body = body.is_empty();
    let upload = async {
        let result = async {
            if !body.is_empty() {
                sender.stream.send_data(body).await?;
            }
            sender.stream.finish().await
        }
        .await;
        sender.finished = matches!(
            result,
            Ok(()) | Err(h3::error::StreamError::RemoteTerminate { .. })
        );
    };
    let download = async {
        let mut head = recv.recv_response().await.map_err(error)?;
        let mut interim = 0;
        while head.status().is_informational() {
            interim += 1;
            if interim > 16 {
                return Err("too many interim HTTP/3 responses".into());
            }
            head = recv.recv_response().await.map_err(error)?;
        }
        let prealloc = http_fields::content_length_hint(head.headers())
            .unwrap_or(0)
            .min(limit)
            .min(4 * 1024 * 1024);
        let mut body = H3BodyBuf::with_hint(prealloc);
        while let Some(chunk) = recv.recv_data().await.map_err(error)? {
            if let Err(err) = body.append(chunk, limit) {
                recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
                return Err(err);
            }
        }
        recv.recv_trailers().await.map_err(error)?;
        let shared = body.into_shared();
        http_fields::check_body(head.headers(), shared.len(), Some((&method, head.status())))?;
        Ok(http_fields::response(head.status(), head.headers(), shared))
    };
    if empty_body {
        upload.await;
        return download.await;
    }
    tokio::pin!(download);
    tokio::select! {
        biased;
        response = &mut download => response,
        // The peer may stop the upload and still send a valid final response.
        _ = upload => download.await,
    }
}

async fn exchange(
    client: &Client,
    head: Request<()>,
    body: Bytes,
    limit: usize,
) -> Result<Value> {
    exchange_owned(client.sender.clone(), head, body, limit).await
}

fn args<const N: usize>(args: Vec<Value>) -> Result<[Value; N]> {
    args.try_into()
        .map_err(|_| "invalid HTTP/3 argument count".into())
}

pub(super) fn try_run_sync(
    cx: &mut Context,
    op: &str,
    argv: &[Value],
) -> Option<Result<Value>> {
    match (op, argv) {
        ("listen", [Value::Text(addr), Value::Text(cert), Value::Text(key)]) => Some((|| {
            cx.insert(listen(addr.parse().map_err(error)?, cert, key)?)
        })()),
        ("local_addr", [Value::U64(id)]) => Some((|| {
            Ok(Value::Text(
                cx.get::<Listener>(*id)?
                    .0
                    .local_addr()
                    .map_err(error)?
                    .to_string(),
            ))
        })()),
        ("accept_request", [Value::U64(id)]) => {
            let server = match cx.get::<Server>(*id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            match try_next_request_sync(&server)? {
                Ok(incoming) => Some(cx.insert_transient(incoming)),
                Err(e) => Some(Err(e)),
            }
        }
        ("read_request", [Value::U64(id)]) => {
            let incoming = match cx.get::<Incoming>(*id) {
                Ok(inc) => inc,
                Err(e) => return Some(Err(e)),
            };
            try_read_request_sync(&incoming, cx.limit())
        }
        ("respond", [Value::U64(id), Value::U64(status), fields, Value::Bytes(body)]) => {
            let incoming = match cx.get::<Incoming>(*id) {
                Ok(inc) => inc,
                Err(e) => return Some(Err(e)),
            };
            let prep = (|| -> Result<Response<()>> {
                let mut head = Response::builder()
                    .status(u16::try_from(*status).map_err(error)?)
                    .body(())
                    .map_err(error)?;
                *head.headers_mut() = http_fields::headers_ref(fields)?;
                if head.status().is_informational() {
                    return Err("respond requires a final status".into());
                }
                if body.len() > cx.limit() {
                    return Err("HTTP/3 body exceeds byte limit".into());
                }
                http_fields::check_body(
                    head.headers(),
                    body.len(),
                    Some((&incoming.method, head.status())),
                )?;
                Ok(head)
            })();
            let head = match prep {
                Ok(h) => h,
                Err(e) => return Some(Err(e)),
            };
            let payload = if body.is_empty() { Bytes::new() } else { Bytes::from_owner(body.clone()) };
            let res = try_respond_sync(&incoming, head, payload)?;
            if let Err(e) = cx.close(*id) {
                return Some(Err(e));
            }
            Some(res.map(|()| Value::Bool(true)))
        }
        _ => None,
    }
}

pub(super) async fn run(cx: &mut Context, op: &str, argv: Vec<Value>) -> Result<Value> {
    let invalid = "invalid HTTP/3 argument types";
    match op {
        "listen" => {
            let [Value::Text(addr), Value::Text(cert), Value::Text(key)] = args(argv)? else {
                return Err(invalid.into());
            };
            cx.insert(listen(addr.parse().map_err(error)?, &cert, &key)?)
        }
        "local_addr" => {
            let [Value::U64(id)] = args(argv)? else {
                return Err(invalid.into());
            };
            Ok(Value::Text(
                cx.get::<Listener>(id)?
                    .0
                    .local_addr()
                    .map_err(error)?
                    .to_string(),
            ))
        }
        "connect" => {
            let [Value::Text(addr), Value::Text(name), Value::Text(ca)] = args(argv)? else {
                return Err(invalid.into());
            };
            let tick_rx = cx.tick.as_ref().map(|tx| tx.subscribe());
            cx.insert(connect(addr.parse().map_err(error)?, &name, &ca, tick_rx).await?)
        }
        "accept" => {
            let [Value::U64(id)] = args(argv)? else {
                return Err(invalid.into());
            };
            let listener = cx.get::<Listener>(id)?;
            let tick_rx = cx.tick.as_ref().map(|tx| tx.subscribe());
            cx.insert(accept(&listener, tick_rx).await?)
        }
        "accept_request" => {
            let [Value::U64(id)] = args(argv)? else {
                return Err(invalid.into());
            };
            let server = cx.get::<Server>(id)?;
            cx.insert_transient(next_request(&server).await?)
        }
        "request" => {
            let [Value::U64(id), Value::Text(method), Value::Text(uri), fields, Value::Bytes(body)] =
                args(argv)?
            else {
                return Err(invalid.into());
            };
            let client = cx.get::<Client>(id)?;
            let uri: Uri = uri.parse().map_err(error)?;
            if uri.scheme_str() != Some("https") || uri.authority().is_none() {
                return Err("HTTP/3 requires an absolute https URI".into());
            }
            let mut head = Request::builder()
                .method(method.as_str())
                .uri(uri)
                .body(())
                .map_err(error)?;
            *head.headers_mut() = http_fields::headers(fields)?;
            exchange(&client, head, Bytes::from_owner(body), cx.limit()).await
        }
        "read_request" => {
            let [Value::U64(id)] = args(argv)? else {
                return Err(invalid.into());
            };
            let incoming = cx.get::<Incoming>(id)?;
            read_request(&incoming, cx.limit()).await
        }
        "respond" => {
            let [Value::U64(id), Value::U64(status), fields, Value::Bytes(body)] = args(argv)?
            else {
                return Err(invalid.into());
            };
            let incoming = cx.get::<Incoming>(id)?;
            let mut head = Response::builder()
                .status(u16::try_from(status).map_err(error)?)
                .body(())
                .map_err(error)?;
            *head.headers_mut() = http_fields::headers(fields)?;
            if head.status().is_informational() {
                return Err("respond requires a final status".into());
            }
            if body.len() > cx.limit() {
                return Err("HTTP/3 body exceeds byte limit".into());
            }
            http_fields::check_body(
                head.headers(),
                body.len(),
                Some((&incoming.method, head.status())),
            )?;
            let result = respond(&incoming, head, Bytes::from_owner(body)).await;
            cx.close(id)?;
            result?;
            Ok(Value::Bool(true))
        }
        _ => Err("unknown HTTP/3 operation".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const CERT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/http-service/tls/cert.pem"
    ));
    const KEY: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/http-service/tls/key.pem"
    ));
    const CA: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/http-service/tls/ca.pem"
    ));

    fn fields() -> Value {
        Value::Vector {
            elements: Default::default(),
            capacity: 0,
        }
    }
    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[tokio::test]
    async fn multiplexes_over_quic_and_bounds_each_response() {
        tokio::time::timeout(Duration::from_secs(12), async {
            let mut host = Context::test("http3", 300_000);
            let mut caller = Context::test("http3", 256_000);
            let listener = run(
                &mut host,
                "listen",
                vec![text("127.0.0.1:0"), text(CERT), text(KEY)],
            )
            .await
            .unwrap();
            let addr = run(&mut host, "local_addr", vec![listener.clone()])
                .await
                .unwrap();
            let (server, client) = tokio::join!(
                run(&mut host, "accept", vec![listener]),
                run(
                    &mut caller,
                    "connect",
                    vec![addr, text("localhost"), text(CA)]
                )
            );
            let server = server.unwrap();
            let Value::U64(client_id) = client.unwrap() else {
                panic!("client handle")
            };
            let client = caller.get::<Client>(client_id).unwrap();
            // Use a payload beyond the stream receive window to exercise flow control.
            let first_bytes = vec![0xfe; 160_000];
            let first = exchange(
                &client,
                Request::post("https://localhost/a").body(()).unwrap(),
                Bytes::from(first_bytes.clone()),
                256_000,
            );
            let second = exchange(
                &client,
                Request::post("https://localhost/b").body(()).unwrap(),
                Bytes::from_static(b"short"),
                256_000,
            );
            let oversized = exchange(
                &client,
                Request::get("https://localhost/c").body(()).unwrap(),
                Bytes::new(),
                10,
            );
            let serve = async {
                // Hold all three streams before replying, forcing multiplexing on one connection.
                let mut replies = vec![];
                for _ in 0..3 {
                    let id = run(&mut host, "accept_request", vec![server.clone()])
                        .await
                        .unwrap();
                    let Value::Vector { elements, .. } =
                        run(&mut host, "read_request", vec![id.clone()])
                            .await
                            .unwrap()
                    else {
                        panic!("request")
                    };
                    assert!(run(&mut host, "read_request", vec![id.clone()])
                        .await
                        .is_err());
                    let Value::Bytes(uri) = &elements[1] else {
                        panic!("uri")
                    };
                    let data = if uri.ends_with(b"/c") {
                        Value::Bytes(vec![42; 20].into())
                    } else {
                        elements[2].clone()
                    };
                    replies.push((id, data));
                }
                for (id, data) in replies.into_iter().rev() {
                    run(
                        &mut host,
                        "respond",
                        vec![id.clone(), Value::U64(201), fields(), data],
                    )
                    .await
                    .unwrap();
                    assert!(run(&mut host, "read_request", vec![id]).await.is_err());
                }
            };
            let (first, second, oversized, ()) = tokio::join!(first, second, oversized, serve);
            for (reply, body) in [(first, first_bytes), (second, b"short".to_vec())] {
                let Value::Vector { elements, .. } = reply.unwrap() else {
                    panic!("response")
                };
                assert_eq!(
                    &elements[..2],
                    &[Value::Bytes(b"201".to_vec().into()), Value::Bytes(body.into())]
                );
            }
            assert!(oversized.unwrap_err().contains("limit"));
            let post = vec![
                Value::U64(client_id),
                text("POST"),
                text("https://localhost/upload"),
                fields(),
                Value::Bytes(vec![8; 240_000].into()),
            ];
            let early = async {
                let id = run(&mut host, "accept_request", vec![server.clone()])
                    .await
                    .unwrap();
                let Value::U64(handle) = id else {
                    panic!("request handle")
                };
                let incoming = host.get::<Incoming>(handle).unwrap();
                let (_, mut reader, _) = incoming.reader.lock().unwrap().take().unwrap();
                // A stopped upload still has an independent, valid response.
                reader.stop_sending(Code::H3_REQUEST_CANCELLED);
                run(
                    &mut host,
                    "respond",
                    vec![
                        Value::U64(handle),
                        Value::U64(413),
                        fields(),
                        Value::Bytes(vec![].into()),
                    ],
                )
                .await
                .unwrap();
            };
            let (reply, ()) = tokio::join!(run(&mut caller, "request", post), early);
            let Value::Vector { elements, .. } = reply.unwrap() else {
                panic!("early response")
            };
            assert_eq!(elements[0], Value::Bytes(b"413".to_vec().into()));
            let mut sender = client.sender.clone();
            let request = sender
                .send_request(Request::get("https://localhost/retire").body(()).unwrap())
                .await
                .unwrap();
            let id = run(&mut host, "accept_request", vec![server])
                .await
                .unwrap();
            let Value::U64(handle) = id else {
                panic!("request handle")
            };
            let response = |status| {
                vec![
                    Value::U64(handle),
                    Value::U64(status),
                    fields(),
                    Value::Bytes(vec![].into()),
                ]
            };
            assert!(run(&mut host, "respond", response(103)).await.is_err());
            let incoming = host.get::<Incoming>(handle).unwrap();
            drop(std::mem::replace(&mut *incoming.writer.lock().unwrap(), WriterState::Done));
            assert!(run(&mut host, "respond", response(200)).await.is_err());
            assert!(host.get::<Incoming>(handle).is_err());
            drop(request);
            let bad = vec![
                Value::U64(client_id),
                text("POST"),
                text("http://localhost/"),
                fields(),
                Value::Bytes(vec![].into()),
            ];
            assert!(run(&mut caller, "request", bad).await.is_err());
        })
        .await
        .expect("QUIC loopback timeout");
    }

    #[tokio::test]
    async fn rejects_untrusted_certificate_and_wrong_server_name() {
        for (name, ca) in [("localhost", ""), ("other.test", CA)] {
            let listener = listen("127.0.0.1:0".parse().unwrap(), CERT, KEY).unwrap();
            let addr = listener.0.local_addr().unwrap();
            let (server, client) = tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(accept(&listener, None), connect(addr, name, ca, None))
            })
            .await
            .expect("TLS verification timeout");
            assert!(server.is_err());
            assert!(client.is_err());
        }
    }
}
