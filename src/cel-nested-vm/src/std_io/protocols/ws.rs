//! HTTP/1.1 WebSocket Upgrade and bounded RFC 6455 message streams.
use super::{Context, Value};
use bytes::Bytes;
use celc_mir::sum_layout::SharedBytes;
use futures_util::{
    stream::{SplitSink, SplitStream},
    Sink, SinkExt, Stream as FuturesStream, StreamExt,
};
use std::{
    pin::Pin,
    sync::atomic::Ordering,
    task::{Context as TaskContext, Poll, Waker},
};
use http::{header::SEC_WEBSOCKET_PROTOCOL, HeaderMap, HeaderName, HeaderValue, Uri};
use std::{fmt::Display, net::SocketAddr};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::Mutex,
};
use tokio_rustls::{rustls::pki_types::ServerName, TlsAcceptor, TlsConnector};
use tokio_tungstenite::{
    accept_hdr_async_with_config, client_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        handshake::server::{Request, Response},
        protocol::{frame::coding::CloseCode, CloseFrame, WebSocketConfig},
        Message, Utf8Bytes,
    },
    WebSocketStream,
};

fn error(e: impl Display) -> String {
    e.to_string()
}

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::sync::Arc;

#[cfg(target_os = "linux")]
thread_local! {
    static DIRECT_WS_SYNC_POLL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(target_os = "linux")]
struct DirectSyncGuard(bool);

#[cfg(target_os = "linux")]
impl DirectSyncGuard {
    #[inline]
    fn enter() -> Self {
        let prev = DIRECT_WS_SYNC_POLL.with(|c| c.replace(true));
        Self(prev)
    }
}

#[cfg(target_os = "linux")]
impl Drop for DirectSyncGuard {
    #[inline]
    fn drop(&mut self) {
        DIRECT_WS_SYNC_POLL.with(|c| c.set(self.0));
    }
}

#[cfg(target_os = "linux")]
#[inline]
fn is_direct_ws_sync_poll() -> bool {
    DIRECT_WS_SYNC_POLL.with(|c| c.get())
}

#[cfg(target_os = "linux")]
struct DirectWsTcp(TcpStream);

#[cfg(target_os = "linux")]
impl AsyncRead for DirectWsTcp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if is_direct_ws_sync_poll() {
            // Zero-memset non-blocking recv directly into unfilled MaybeUninit slice,
            // bypassing Tokio's cached Registration readiness bit (which stays 0 when
            // DirectPoller wakes the actor without Tokio's reactor polling epoll).
            let unfilled = unsafe { buf.unfilled_mut() };
            match cel_net::sockets::try_read_raw_fd_uninit(self.0.as_raw_fd(), unfilled) {
                Ok(n) => {
                    unsafe {
                        buf.assume_init(n);
                    }
                    buf.advance(n);
                    Poll::Ready(Ok(()))
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Poll::Pending,
                Err(e) => Poll::Ready(Err(e)),
            }
        } else {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }
}

#[cfg(target_os = "linux")]
impl AsyncWrite for DirectWsTcp {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if is_direct_ws_sync_poll() {
            match cel_net::sockets::try_write_raw_fd(self.0.as_raw_fd(), buf) {
                Ok(n) => Poll::Ready(Ok(n)),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Poll::Pending,
                Err(e) => Poll::Ready(Err(e)),
            }
        } else {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        if is_direct_ws_sync_poll() {
            Poll::Ready(Ok(()))
        } else {
            Pin::new(&mut self.0).poll_flush(cx)
        }
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}
type Stream = WebSocketStream<Box<dyn Transport>>;

struct Listener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
}

pub(crate) struct Session {
    /// Declared FIRST so `DirectFdWaiter::drop` deregisters from `DirectPoller`
    /// BEFORE `reader`/`writer` drop the underlying `TcpStream` fd.
    #[cfg(target_os = "linux")]
    direct_waiter: std::sync::OnceLock<Arc<cel_net::sockets::DirectFdWaiter>>,
    #[cfg(target_os = "linux")]
    raw_fd: std::os::fd::RawFd,
    reader: Mutex<SplitStream<Stream>>,
    writer: Arc<Mutex<SplitSink<Stream, Message>>>,
    rt: tokio::runtime::Handle,
    handshake: Vec<Vec<u8>>,
    /// O(1) tag of the message queued by `try_send_sync` via `start_send` when `poll_flush`
    /// returned `Pending`, guarded by `has_pending_send` so the common path stays lock-free.
    has_pending_send: std::sync::atomic::AtomicBool,
    pending_send: std::sync::Mutex<Option<PendingSendTag>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PendingSendTag {
    kind: u8,
    len: usize,
    ptr: usize,
}

#[inline]
fn message_tag(message: &Message) -> PendingSendTag {
    match message {
        Message::Text(s) => PendingSendTag {
            kind: 1,
            len: s.len(),
            ptr: if s.is_empty() { 0 } else { s.as_ptr() as usize },
        },
        Message::Binary(b) => PendingSendTag {
            kind: 2,
            len: b.len(),
            ptr: if b.is_empty() { 0 } else { b.as_ptr() as usize },
        },
        Message::Ping(b) => PendingSendTag {
            kind: 9,
            len: b.len(),
            ptr: if b.is_empty() { 0 } else { b.as_ptr() as usize },
        },
        Message::Pong(b) => PendingSendTag {
            kind: 10,
            len: b.len(),
            ptr: if b.is_empty() { 0 } else { b.as_ptr() as usize },
        },
        Message::Close(None) => PendingSendTag { kind: 8, len: 0, ptr: 0 },
        Message::Close(Some(frame)) => PendingSendTag {
            kind: 8,
            len: 2 + frame.reason.len(),
            ptr: u16::from(frame.code) as usize,
        },
        Message::Frame(f) => PendingSendTag {
            kind: 0,
            len: f.payload().len(),
            ptr: f.payload().as_ptr() as usize,
        },
    }
}

#[cfg(target_os = "linux")]
pub(super) struct WsEntry(pub(super) Arc<Session>);

#[cfg(target_os = "linux")]
impl Drop for WsEntry {
    fn drop(&mut self) {
        if let Some(w) = self.0.direct_waiter.get() {
            w.close_now();
        }
    }
}

fn target(uri: &Uri) -> &str {
    uri.path_and_query().map_or("/", |part| part.as_str())
}

fn handshake_info(path: &str, selected: &str, headers: &HeaderMap) -> Result<Vec<Vec<u8>>, String> {
    let size = headers
        .iter()
        .fold(path.len() + selected.len(), |n, (key, value)| {
            n + key.as_str().len() + value.len()
        });
    let max_bytes=celc_mir::http::max_http_header_bytes();let max_headers=celc_mir::http::max_http_headers();if size > max_bytes || headers.len() > max_headers { return Err(format!("WebSocket handshake metadata exceeds {max_bytes} bytes or {max_headers} fields")); }
    let mut info = vec![path.as_bytes().to_vec(), selected.as_bytes().to_vec()];
    for (key, value) in headers {
        info.push(key.as_str().as_bytes().to_vec());
        info.push(value.as_bytes().to_vec());
    }
    Ok(info)
}

fn protocol_list<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Vec<&'a str>, String> {
    let mut protocols = Vec::new();
    for name in names {
        if protocols.contains(&name)
            || HeaderName::from_bytes(name.as_bytes()).is_err()
        {
            return Err("expected distinct valid WebSocket subprotocol tokens".into());
        }
        protocols.push(name);
    }
    Ok(protocols)
}

fn protocols_from_values(values: &[Value]) -> Result<Vec<&str>, String> {
    let mut names = Vec::new();
    for value in values {
        let Value::Text(name) = value else {
            return Err("expected a WebSocket subprotocol name".into());
        };
        names.push(name.as_str());
    }
    protocol_list(names)
}

fn negotiate(request: &Request, protocols: &[&str]) -> Result<Option<HeaderValue>, String> {
    // The library derives the response from the supplied key verbatim. Verify
    // that it is the canonical Base64 form of the required 16-byte nonce.
    let headers = request.headers();
    let mut hosts = headers.get_all(http::header::HOST).iter();
    let valid_host = hosts
        .next()
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<http::uri::Authority>().ok())
        .is_some_and(|s| !s.host().is_empty() && !s.as_str().contains('@'));
    if !valid_host || hosts.next().is_some() {
        return Err("WebSocket handshake requires one Host".into());
    }
    let mut keys = headers.get_all(http::header::SEC_WEBSOCKET_KEY).iter();
    let key = keys.next().ok_or("missing WebSocket key")?.as_bytes();
    if keys.next().is_some()
        || key.len() != 24
        || !key.ends_with(b"==")
        || !b"AQgw".contains(&key[21])
        || !key[..21]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/'))
    {
        return Err("invalid WebSocket handshake key".into());
    }
    let mut tokens = Vec::new();
    for value in request.headers().get_all(SEC_WEBSOCKET_PROTOCOL) {
        let text = value.to_str().map_err(error)?;
        for name in text.split(',') {
            if tokens.len() == 32 {
                return Err("too many offered WebSocket subprotocols".into());
            }
            tokens.push(name.trim_matches([' ', '\t']));
        }
    }
    let offered = protocol_list(tokens)?;
    if protocols.is_empty() {
        return Ok(None);
    }
    let selected = protocols
        .iter()
        .find(|p| offered.contains(p))
        .ok_or("no shared WebSocket subprotocol")?;
    Ok(Some(HeaderValue::from_str(selected).map_err(error)?))
}

fn config(limit: usize) -> WebSocketConfig {
    const WRITE_BUF: usize = 16 * 1024;
    WebSocketConfig::default()
        .read_buffer_size(limit.clamp(128, 1024 * 1024))
        .write_buffer_size(WRITE_BUF)
        .max_write_buffer_size(limit.saturating_add(WRITE_BUF + 65536))
        .max_message_size(Some(limit))
        .max_frame_size(Some(limit))
}

impl Listener {
    async fn bind(address: &str, cert: &str, key: &str) -> Result<Self, String> {
        let address: SocketAddr = address.parse().map_err(error)?;
        let tls = if cert.is_empty() && key.is_empty() {
            None
        } else {
            Some(TlsAcceptor::from(cel_tls::server_config(
                cert.as_bytes(),
                key.as_bytes(),
            )?))
        };
        Ok(Self {
            tcp: TcpListener::bind(address).await.map_err(error)?,
            tls,
        })
    }

    async fn accept(&self, limit: usize, protocols: &[&str]) -> Result<Session, String> {
        let (socket, _) = self.tcp.accept().await.map_err(error)?;
        socket.set_nodelay(true).map_err(error)?;
        #[cfg(target_os = "linux")]
        let raw_fd = socket.as_raw_fd();
        #[cfg(target_os = "linux")]
        let socket = DirectWsTcp(socket);
        let transport: Box<dyn Transport> = match &self.tls {
            Some(acceptor) => Box::new(acceptor.accept(socket).await.map_err(error)?),
            None => Box::new(socket),
        };
        let mut info = Vec::new();
        #[allow(clippy::result_large_err)]
        let callback = |request: &Request, mut response: Response| {
            let reject = |message: String| {
                http::Response::builder()
                    .status(400)
                    .body(Some(message))
                    .unwrap()
            };
            let selected = negotiate(request, protocols).map_err(reject)?;
            let name = selected
                .as_ref()
                .and_then(|s| s.to_str().ok())
                .unwrap_or("");
            info =
                handshake_info(target(request.uri()), name, request.headers()).map_err(reject)?;
            if let Some(value) = selected {
                response.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, value);
            }
            Ok(response)
        };
        let stream = accept_hdr_async_with_config(transport, callback, Some(config(limit)))
            .await
            .map_err(error)?;
        Ok(Session::new(stream, info, #[cfg(target_os = "linux")] raw_fd))
    }
}

impl Session {
    fn new(
        stream: Stream,
        handshake: Vec<Vec<u8>>,
        #[cfg(target_os = "linux")] raw_fd: std::os::fd::RawFd,
    ) -> Self {
        let (writer, reader) = stream.split();
        Self {
            #[cfg(target_os = "linux")]
            direct_waiter: std::sync::OnceLock::new(),
            #[cfg(target_os = "linux")]
            raw_fd,
            reader: Mutex::new(reader),
            writer: Arc::new(Mutex::new(writer)),
            rt: tokio::runtime::Handle::current(),
            handshake,
            has_pending_send: std::sync::atomic::AtomicBool::new(false),
            pending_send: std::sync::Mutex::new(None),
        }
    }

    #[cfg(target_os = "linux")]
    fn attach_direct_poller(&self, id: u64, poller: Arc<cel_net::sockets::DirectPoller>) {
        let _ = self
            .direct_waiter
            .set(cel_net::sockets::DirectFdWaiter::new(self.raw_fd, id, poller));
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(crate) fn wake_direct_reader(&self, readable: bool, timed_out: bool) -> bool {
        self.direct_waiter
            .get()
            .is_some_and(|w| w.wake_direct_reader(readable, timed_out))
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(crate) fn expire_direct_io(&self, now: std::time::Instant) {
        if let Some(w) = self.direct_waiter.get() {
            w.expire_direct_io(now);
        }
    }

    #[cfg(target_os = "linux")]
    #[inline]
    pub(crate) fn cancel_direct_reader(&self) {
        if let Some(w) = self.direct_waiter.get() {
            w.cancel_direct_reader();
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn try_recv_or_arm<F, A>(
        &self,
        actor_id: u64,
        ticket: cel_net::sockets::DirectReadTicket,
        make_hook: F,
        on_before_arm: A,
    ) -> cel_net::sockets::DirectFdArm<Result<(u8, SharedBytes), String>>
    where
        F: FnOnce() -> Arc<dyn cel_net::sockets::DirectReadHook>,
        A: FnOnce() -> Option<std::time::Instant>,
    {
        let Some(waiter) = self.direct_waiter.get() else {
            return cel_net::sockets::DirectFdArm::Fallback;
        };
        waiter.try_arm_with(actor_id, ticket, make_hook, on_before_arm, || {
            self.try_recv_direct()
        })
    }

    pub(crate) fn try_send_inline(
        &self,
        opcode: u64,
        body: SharedBytes,
        limit: usize,
    ) -> Option<Result<(), String>> {
        let message = match outgoing(opcode, body, limit) {
            Ok(m) => m,
            Err(e) => return Some(Err(e)),
        };
        self.try_send_sync(message)
    }

    async fn connect(
        address: &str,
        uri: &str,
        ca: &str,
        limit: usize,
        protocols: &[&str],
    ) -> Result<Self, String> {
        let address: SocketAddr = address.parse().map_err(error)?;
        let uri: http::Uri = uri.parse().map_err(error)?;
        let host = uri.host().ok_or("WebSocket URI requires a host")?;
        let tls = match uri.scheme_str() {
            Some("wss") => {
                let host = host
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    .unwrap_or(host);
                let name = ServerName::try_from(host.to_owned()).map_err(error)?;
                let config = if ca.is_empty() {
                    cel_tls::client_config_public()?
                } else {
                    cel_tls::client_config_with_ca(ca.as_bytes())?
                };
                Some((name, TlsConnector::from(config)))
            }
            Some("ws") if ca.is_empty() => None,
            Some("ws") => return Err("a WebSocket CA requires a wss URI".into()),
            _ => return Err("WebSocket URI scheme must be ws or wss".into()),
        };
        let socket = TcpStream::connect(address).await.map_err(error)?;
        socket.set_nodelay(true).map_err(error)?;
        #[cfg(target_os = "linux")]
        let raw_fd = socket.as_raw_fd();
        #[cfg(target_os = "linux")]
        let socket = DirectWsTcp(socket);
        let transport: Box<dyn Transport> = match tls {
            Some((name, connector)) => {
                Box::new(connector.connect(name, socket).await.map_err(error)?)
            }
            None => Box::new(socket),
        };
        let path = target(&uri).to_owned();
        let mut request = uri.into_client_request().map_err(error)?;
        if !protocols.is_empty() {
            request.headers_mut().insert(
                SEC_WEBSOCKET_PROTOCOL,
                HeaderValue::from_str(&protocols.join(", ")).map_err(error)?,
            );
        }
        let (stream, response) = client_async_with_config(request, transport, Some(config(limit)))
            .await
            .map_err(error)?;
        if response.headers().contains_key("sec-websocket-extensions")
            || response
                .headers()
                .get_all(SEC_WEBSOCKET_PROTOCOL)
                .iter()
                .count()
                > 1
        {
            return Err(
                "unsupported extensions or duplicate selected WebSocket subprotocol".into(),
            );
        }
        let selected = response
            .headers()
            .get(SEC_WEBSOCKET_PROTOCOL)
            .and_then(|s| s.to_str().ok())
            .unwrap_or("");
        let info = handshake_info(&path, selected, response.headers())?;
        Ok(Self::new(stream, info, #[cfg(target_os = "linux")] raw_fd))
    }

    async fn recv(&self) -> Result<(u8, SharedBytes), String> {
        let mut reader = self.reader.lock().await;
        let message = reader
            .next()
            .await
            .ok_or("WebSocket connection closed")?
            .map_err(error)?;
        // tungstenite queues the protocol response when it reads a Ping or Close.
        // Flush even when the caller waits for the peer before issuing its next read.
        if matches!(message, Message::Ping(_) | Message::Close(_)) {
            self.writer.lock().await.flush().await.map_err(error)?;
        }
        Ok(match message {
            Message::Text(s) => (1, SharedBytes::from_owner(Bytes::from(s))),
            Message::Binary(b) => (2, SharedBytes::from_owner(b)),
            Message::Close(frame) => {
                let mut bytes = Vec::new();
                if let Some(frame) = frame {
                    bytes.extend_from_slice(&u16::from(frame.code).to_be_bytes());
                    bytes.extend_from_slice(frame.reason.as_bytes());
                }
                (8, SharedBytes::from_vec(bytes))
            }
            Message::Ping(b) => (9, SharedBytes::from_owner(b)),
            Message::Pong(b) => (10, SharedBytes::from_owner(b)),
            Message::Frame(_) => return Err("unexpected raw WebSocket frame".into()),
        })
    }

    async fn send(&self, message: Message) -> Result<(), String> {
        let mut writer = self.writer.lock().await;
        if self.has_pending_send.swap(false, Ordering::AcqRel) {
            let pending = self.pending_send.lock().unwrap_or_else(|e| e.into_inner()).take();
            if pending == Some(message_tag(&message)) {
                return writer.flush().await.map_err(error);
            }
            writer.flush().await.map_err(error)?;
        }
        writer.send(message).await.map_err(error)
    }

    #[inline]
    fn flush_protocol_reply_nonblocking(&self, tcx: &mut TaskContext<'_>) -> Result<(), String> {
        let needs_async_flush = match self.writer.try_lock() {
            Ok(mut writer) => match Pin::new(&mut *writer).poll_flush(tcx) {
                Poll::Ready(Ok(())) => false,
                Poll::Ready(Err(e)) => return Err(error(e)),
                Poll::Pending => true,
            },
            Err(_) => true,
        };
        if needs_async_flush {
            let writer = Arc::clone(&self.writer);
            self.rt.spawn(async move {
                let _ = writer.lock().await.flush().await;
            });
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn try_recv_direct(&self) -> cel_net::sockets::DirectFdTry<Result<(u8, SharedBytes), String>> {
        let Ok(mut reader) = self.reader.try_lock() else {
            return cel_net::sockets::DirectFdTry::Fallback;
        };
        let _guard = DirectSyncGuard::enter();
        let waker = Waker::noop();
        let mut tcx = TaskContext::from_waker(waker);
        match Pin::new(&mut *reader).poll_next(&mut tcx) {
            Poll::Pending => cel_net::sockets::DirectFdTry::WouldBlock,
            Poll::Ready(None) => {
                cel_net::sockets::DirectFdTry::Ready(Err("WebSocket connection closed".into()))
            }
            Poll::Ready(Some(Err(e))) => cel_net::sockets::DirectFdTry::Ready(Err(error(e))),
            Poll::Ready(Some(Ok(message))) => {
                if matches!(message, Message::Ping(_) | Message::Close(_)) {
                    if let Err(e) = self.flush_protocol_reply_nonblocking(&mut tcx) {
                        return cel_net::sockets::DirectFdTry::Ready(Err(e));
                    }
                }
                cel_net::sockets::DirectFdTry::Ready(match message {
                    Message::Text(s) => Ok((1, SharedBytes::from_owner(Bytes::from(s)))),
                    Message::Binary(b) => Ok((2, SharedBytes::from_owner(b))),
                    Message::Close(frame) => {
                        let mut bytes = Vec::new();
                        if let Some(frame) = frame {
                            bytes.extend_from_slice(&u16::from(frame.code).to_be_bytes());
                            bytes.extend_from_slice(frame.reason.as_bytes());
                        }
                        Ok((8, SharedBytes::from_vec(bytes)))
                    }
                    Message::Ping(b) => Ok((9, SharedBytes::from_owner(b))),
                    Message::Pong(b) => Ok((10, SharedBytes::from_owner(b))),
                    Message::Frame(_) => Err("unexpected raw WebSocket frame".into()),
                })
            }
        }
    }

    fn try_recv_sync(&self) -> Option<Result<(u8, SharedBytes), String>> {
        let mut reader = self.reader.try_lock().ok()?;
        #[cfg(target_os = "linux")]
        let _guard = DirectSyncGuard::enter();
        let waker = Waker::noop();
        let mut tcx = TaskContext::from_waker(waker);
        match Pin::new(&mut *reader).poll_next(&mut tcx) {
            Poll::Pending => None,
            Poll::Ready(None) => Some(Err("WebSocket connection closed".into())),
            Poll::Ready(Some(Err(e))) => Some(Err(error(e))),
            Poll::Ready(Some(Ok(message))) => {
                if matches!(message, Message::Ping(_) | Message::Close(_)) {
                    if let Err(e) = self.flush_protocol_reply_nonblocking(&mut tcx) {
                        return Some(Err(e));
                    }
                }
                Some(match message {
                    Message::Text(s) => Ok((1, SharedBytes::from_owner(Bytes::from(s)))),
                    Message::Binary(b) => Ok((2, SharedBytes::from_owner(b))),
                    Message::Close(frame) => {
                        let mut bytes = Vec::new();
                        if let Some(frame) = frame {
                            bytes.extend_from_slice(&u16::from(frame.code).to_be_bytes());
                            bytes.extend_from_slice(frame.reason.as_bytes());
                        }
                        Ok((8, SharedBytes::from_vec(bytes)))
                    }
                    Message::Ping(b) => Ok((9, SharedBytes::from_owner(b))),
                    Message::Pong(b) => Ok((10, SharedBytes::from_owner(b))),
                    Message::Frame(_) => Err("unexpected raw WebSocket frame".into()),
                })
            }
        }
    }

    fn try_send_sync(&self, message: Message) -> Option<Result<(), String>> {
        let mut writer = self.writer.try_lock().ok()?;
        #[cfg(target_os = "linux")]
        let _guard = DirectSyncGuard::enter();
        let waker = Waker::noop();
        let mut tcx = TaskContext::from_waker(waker);
        let tag = message_tag(&message);
        if self.has_pending_send.load(Ordering::Acquire) {
            match Pin::new(&mut *writer).poll_flush(&mut tcx) {
                Poll::Ready(Ok(())) => {
                    let pending = self.pending_send.lock().unwrap_or_else(|e| e.into_inner()).take();
                    self.has_pending_send.store(false, Ordering::Release);
                    if pending == Some(tag) {
                        return Some(Ok(()));
                    }
                }
                Poll::Ready(Err(e)) => {
                    let _ = self.pending_send.lock().unwrap_or_else(|e| e.into_inner()).take();
                    self.has_pending_send.store(false, Ordering::Release);
                    return Some(Err(error(e)));
                }
                Poll::Pending => return None,
            }
        }
        match Pin::new(&mut *writer).poll_ready(&mut tcx) {
            Poll::Pending => return None,
            Poll::Ready(Err(e)) => return Some(Err(error(e))),
            Poll::Ready(Ok(())) => {}
        }
        if let Err(e) = Pin::new(&mut *writer).start_send(message) {
            return Some(Err(error(e)));
        }
        match Pin::new(&mut *writer).poll_flush(&mut tcx) {
            Poll::Ready(Ok(())) => Some(Ok(())),
            Poll::Ready(Err(e)) => Some(Err(error(e))),
            Poll::Pending => {
                *self.pending_send.lock().unwrap_or_else(|e| e.into_inner()) = Some(tag);
                self.has_pending_send.store(true, Ordering::Release);
                None
            }
        }
    }
}

#[inline]
fn shared_to_bytes(body: SharedBytes) -> Bytes {
    if body.is_empty() {
        Bytes::new()
    } else {
        match body.try_unwrap_or_clone_owner::<Bytes>() {
            Ok(b) => b,
            Err(sb) => Bytes::from_owner(sb),
        }
    }
}

fn outgoing(opcode: u64, body: SharedBytes, limit: usize) -> Result<Message, String> {
    if body.len() > limit || (matches!(opcode, 8..=10) && body.len() > 125) {
        return Err("WebSocket message exceeds the payload limit".into());
    }
    Ok(match opcode {
        1 => Message::Text(Utf8Bytes::try_from(shared_to_bytes(body)).map_err(error)?),
        2 => Message::Binary(shared_to_bytes(body)),
        8 if body.is_empty() => Message::Close(None),
        8 => {
            let [high, low, reason @ ..] = body.as_slice() else {
                return Err("WebSocket close payload needs a two-byte code".into());
            };
            let code = CloseCode::from(u16::from_be_bytes([*high, *low]));
            if !code.is_allowed() {
                return Err("invalid WebSocket close code".into());
            }
            let reason = std::str::from_utf8(reason).map_err(error)?.into();
            Message::Close(Some(CloseFrame { code, reason }))
        }
        9 => Message::Ping(shared_to_bytes(body)),
        10 => Message::Pong(shared_to_bytes(body)),
        _ => return Err("unknown WebSocket message opcode".into()),
    })
}


#[cfg(target_os = "linux")]
fn insert_session(cx: &mut Context, session: Session) -> Result<Value, String> {
    let poller = cx.direct_poller();
    cx.insert_with(|id| {
        if let Some(p) = poller {
            session.attach_direct_poller(id, p);
        }
        Ok(WsEntry(Arc::new(session)))
    })
}

#[cfg(not(target_os = "linux"))]
fn insert_session(cx: &mut Context, session: Session) -> Result<Value, String> {
    cx.insert(session)
}

#[cfg(target_os = "linux")]
fn get_session(cx: &Context, id: u64) -> Result<Arc<Session>, String> {
    Ok(Arc::clone(&cx.get::<WsEntry>(id)?.0))
}

#[cfg(not(target_os = "linux"))]
fn get_session(cx: &Context, id: u64) -> Result<std::sync::Arc<Session>, String> {
    cx.get::<Session>(id)
}

pub(super) fn try_run_sync(
    cx: &mut Context,
    op: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    match (op, args) {
        ("local_addr", [Value::U64(id)]) => Some((|| {
            Ok(Value::Text(
                cx.get::<Listener>(*id)?
                    .tcp
                    .local_addr()
                    .map_err(error)?
                    .to_string(),
            ))
        })()),
        ("handshake_info", [Value::U64(id)]) => Some((|| {
            let session = get_session(cx, *id)?;
            if session.handshake.iter().map(Vec::len).sum::<usize>() > cx.limit() {
                return Err("WebSocket handshake metadata exceeds the output byte limit".into());
            }
            let elements = session
                .handshake
                .iter()
                .cloned()
                .map(Value::bytes)
                .collect::<Vec<_>>();
            Ok(Value::Vector {
                capacity: elements.len(),
                elements: elements.into(),
            })
        })()),
        ("recv", [Value::U64(id)]) => {
            let session = match get_session(cx, *id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            match session.try_recv_sync()? {
                Ok((opcode, body)) => {
                    if opcode == 8 {
                        if let Err(e) = cx.close(*id) {
                            return Some(Err(e));
                        }
                    }
                    Some(Ok(Value::Vector {
                        elements: vec![Value::Bytes(vec![opcode].into()), Value::Bytes(body)].into(),
                        capacity: 2,
                    }))
                }
                Err(e) => {
                    let _ = cx.close(*id);
                    Some(Err(e))
                }
            }
        }
        ("send", [Value::U64(id), Value::U64(opcode), Value::Bytes(body)]) => {
            if body.len() > 4 * 1024 * 1024 {
                return None;
            }
            let session = match get_session(cx, *id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let message = match outgoing(*opcode, body.clone(), cx.limit()) {
                Ok(m) => m,
                Err(e) => return Some(Err(e)),
            };
            match session.try_send_sync(message)? {
                Ok(()) => Some(Ok(Value::Bool(true))),
                Err(e) => {
                    let _ = cx.close(*id);
                    Some(Err(e))
                }
            }
        }
        _ => None,
    }
}

pub(super) async fn run(cx: &mut Context, op: &str, mut args: Vec<Value>) -> Result<Value, String> {
    match (op, args.as_slice()) {
        ("listen", [Value::Text(address), Value::Text(cert), Value::Text(key)]) => {
            cx.insert(Listener::bind(address, cert, key).await?)
        }
        ("local_addr", [Value::U64(id)]) => Ok(Value::Text(
            cx.get::<Listener>(*id)?
                .tcp
                .local_addr()
                .map_err(error)?
                .to_string(),
        )),
        ("accept", [Value::U64(id)]) => {
            let listener = cx.get::<Listener>(*id)?;
            { let s = listener.accept(cx.limit(), &[]).await?; insert_session(cx, s) }
        }
        ("connect", [Value::Text(address), Value::Text(uri), Value::Text(ca)]) => {
            { let s = Session::connect(address, uri, ca, cx.limit(), &[]).await?; insert_session(cx, s) }
        }
        (
            "connect_protocols",
            [Value::Text(address), Value::Text(uri), Value::Text(ca), Value::Vector { elements, .. }],
        ) => {
            let protocols = protocols_from_values(elements)?;
            { let s = Session::connect(address, uri, ca, cx.limit(), &protocols).await?; insert_session(cx, s) }
        }
        ("accept_protocols", [Value::U64(id), Value::Vector { elements, .. }]) => {
            let listener = cx.get::<Listener>(*id)?;
            let protocols = protocols_from_values(elements)?;
            { let s = listener.accept(cx.limit(), &protocols).await?; insert_session(cx, s) }
        }
        ("handshake_info", [Value::U64(id)]) => {
            let session = get_session(cx, *id)?;
            if session.handshake.iter().map(Vec::len).sum::<usize>() > cx.limit() {
                return Err("WebSocket handshake metadata exceeds the output byte limit".into());
            }
            let elements = session
                .handshake
                .iter()
                .cloned()
                .map(Value::bytes)
                .collect::<Vec<_>>();
            Ok(Value::Vector {
                capacity: elements.len(),
                elements: elements.into(),
            })
        }
        ("recv", [Value::U64(id)]) => {
            let session = get_session(cx, *id)?;
            match session.recv().await {
                Ok((opcode, body)) => {
                    if opcode == 8 {
                        cx.close(*id)?;
                    }
                    Ok(Value::Vector {
                        elements: vec![Value::Bytes(vec![opcode].into()), Value::Bytes(body)].into(),
                        capacity: 2,
                    })
                }
                Err(e) => {
                    cx.close(*id)?;
                    Err(e)
                }
            }
        }
        ("send", [Value::U64(id), Value::U64(opcode), Value::Bytes(_)]) => {
            let (id, opcode) = (*id, *opcode);
            let session = get_session(cx, id)?;
            let Some(Value::Bytes(body)) = args.pop() else {
                unreachable!()
            };
            let message = outgoing(opcode, body, cx.limit())?;
            match session.send(message).await {
                Ok(()) => Ok(Value::Bool(true)),
                Err(e) => {
                    cx.close(id)?;
                    Err(e)
                }
            }
        }
        _ => Err("invalid WebSocket operation or arguments".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    async fn masked_frame(peer: &mut TcpStream, flags: u8, payload: &[u8]) {
        let mask = [1, 2, 3, 4];
        let mut bytes = vec![flags, 0x80 | payload.len() as u8];
        bytes.extend_from_slice(&mask);
        bytes.extend(
            payload
                .iter()
                .enumerate()
                .map(|(i, byte)| byte ^ mask[i % 4]),
        );
        peer.write_all(&bytes).await.unwrap();
    }

    #[tokio::test]
    async fn raw_peer_upgrades_receives_and_closes_a_fragmented_exchange() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = Listener::bind("127.0.0.1:0", "", "").await.unwrap();
            let mut peer = TcpStream::connect(listener.tcp.local_addr().unwrap()).await.unwrap();
            peer.write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
            let session = listener.accept(1024,&[]).await.unwrap();
            assert_eq!(session.handshake[0], b"/test");
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(peer.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(headers).unwrap().to_ascii_lowercase();
            assert!(headers.starts_with("http/1.1 101 "));
            assert!(headers.contains("s3pplmbitxaq9kygzzhzrbk+xoo="));
            // UTF-8 code point split across continuation frames, interleaved with a Ping.
            masked_frame(&mut peer, 0x01, &[0xe7]).await;
            masked_frame(&mut peer, 0x89, b"p").await;
            assert_eq!(session.recv().await.unwrap(), (9, SharedBytes::from_vec(vec![b'p'])));
            let mut pong = [0; 3];
            peer.read_exact(&mut pong).await.unwrap();
            assert_eq!(pong, [0x8a, 1, b'p']);
            masked_frame(&mut peer, 0x80, &[0x8c, 0xab]).await;
            assert_eq!(session.recv().await.unwrap(), (1, SharedBytes::from_vec("猫".as_bytes().to_vec())));
            masked_frame(&mut peer, 0x88, &[3, 232]).await;
            assert_eq!(session.recv().await.unwrap(), (8, SharedBytes::from_vec(vec![3, 232])));
            let mut close = [0; 4];
            peer.read_exact(&mut close).await.unwrap();
            assert_eq!(close, [0x88, 2, 3, 232]);
        }).await.unwrap();
    }

    #[tokio::test]
    async fn wss_verifies_the_name_and_allows_concurrent_send_and_receive() {
        tokio::time::timeout(Duration::from_secs(8), async {
            let listener = Listener::bind("127.0.0.1:0", CERT, KEY).await.unwrap();
            let address = listener.tcp.local_addr().unwrap().to_string();
            let (client, server) = tokio::join!(
                Session::connect(
                    &address,
                    "wss://localhost/path?query=1",
                    CA,
                    2048,
                    &["a", "b"]
                ),
                listener.accept(2048, &["b", "a"])
            );
            let (client, server) = (client.unwrap(), server.unwrap());
            for session in [&client, &server] {
                assert_eq!(session.handshake[0], b"/path?query=1");
                assert_eq!(session.handshake[1], b"b");
            }
            assert!(server.handshake[2..]
                .as_chunks::<2>().0.iter()
                .any(|pair| pair[0] == b"sec-websocket-key"));
            assert!(client.handshake[2..]
                .as_chunks::<2>().0.iter()
                .any(|pair| pair[0] == b"sec-websocket-accept"));
            let (echo, _, ()) = tokio::join!(
                client.recv(),
                client.send(Message::Binary(vec![0, 255].into())),
                async {
                    let (kind, data) = server.recv().await.unwrap();
                    server
                        .send(outgoing(kind.into(), data, 2048).unwrap())
                        .await
                        .unwrap();
                }
            );
            assert_eq!(echo.unwrap(), (2, SharedBytes::from_vec(vec![0, 255])));
            let (bad_client, bad_server) = tokio::join!(
                Session::connect(&address, "wss://wrong.example/path", CA, 2048, &[]),
                listener.accept(2048, &[])
            );
            assert!(bad_client.is_err() && bad_server.is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn message_limit_applies_to_an_entire_incoming_message() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = Listener::bind("127.0.0.1:0", "", "").await.unwrap();
            let address = listener.tcp.local_addr().unwrap().to_string();
            let (client, server) = tokio::join!(
                Session::connect(&address, "ws://localhost/test", "", 128, &[]),
                listener.accept(8, &[])
            );
            let client = client.unwrap();
            client
                .send(Message::Binary(vec![0; 9].into()))
                .await
                .unwrap();
            assert!(server.unwrap().recv().await.is_err());
        })
        .await
        .unwrap();
    }

    #[test]
    fn rejects_invalid_outgoing_messages_before_writing() {
        for (opcode, body) in [
            (0, vec![]),
            (1, vec![255]),
            (8, vec![1]),
            (8, vec![3, 237]),
            (8, vec![3, 232, 255]),
            (9, vec![0; 126]),
            (10, vec![0; 126]),
            (2, vec![0; 257]),
        ] {
            assert!(outgoing(opcode, body.into(), 256).is_err(), "opcode {opcode}");
        }
        assert_eq!(outgoing(8, Vec::new().into(), 256).unwrap(), Message::Close(None));
    }
}
