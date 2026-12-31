//! HTTP/2 sessions over TLS with ALPN, or cleartext prior knowledge.
use super::{http_fields, Context, Value};
use bytes::Bytes;
use h2::{client, server, Reason, RecvStream, SendStream};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use celc_mir::sum_layout::SharedBytes;
use std::{collections::VecDeque, fmt::Display, future::{poll_fn, Future}, net::SocketAddr, pin::Pin, sync::Arc, task::Poll};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::Notify,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const MAX_STREAMS: u32 = 4096;
const HEAD_LIMIT: u32 = 256 * 1024;
const MAX_FRAME_SIZE: u32 = 1024 * 1024;
const INITIAL_STREAM_WINDOW: u32 = 8 * 1024 * 1024;
const INITIAL_CONN_WINDOW: u32 = 32 * 1024 * 1024;
const SEND_BUFFER: usize = 8 * 1024 * 1024;

fn error(e: impl Display) -> String {
    e.to_string()
}

enum Wire {
    Plain(TcpStream),
    TlsServer(tokio_rustls::server::TlsStream<TcpStream>),
    TlsClient(tokio_rustls::client::TlsStream<TcpStream>),
}

impl AsyncRead for Wire {
    #[inline]
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::TlsServer(s) => Pin::new(s).poll_read(cx, buf),
            Self::TlsClient(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Wire {
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::TlsServer(s) => Pin::new(s).poll_write(cx, buf),
            Self::TlsClient(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    #[inline]
    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::TlsServer(s) => Pin::new(s).poll_flush(cx),
            Self::TlsClient(s) => Pin::new(s).poll_flush(cx),
        }
    }

    #[inline]
    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::TlsServer(s) => Pin::new(s).poll_shutdown(cx),
            Self::TlsClient(s) => Pin::new(s).poll_shutdown(cx),
        }
    }

    #[inline]
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            Self::TlsServer(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            Self::TlsClient(s) => Pin::new(s).poll_write_vectored(cx, bufs),
        }
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(s) => s.is_write_vectored(),
            Self::TlsServer(s) => s.is_write_vectored(),
            Self::TlsClient(s) => s.is_write_vectored(),
        }
    }
}

#[inline]
fn shared_to_h2_bytes(body: SharedBytes) -> Bytes {
    if body.is_empty() {
        Bytes::new()
    } else {
        match body.try_unwrap_or_clone_owner::<Bytes>() {
            Ok(b) => b,
            Err(sb) => Bytes::from_owner(sb),
        }
    }
}

struct Listener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
}

impl Listener {
    async fn bind(addr: &str, cert: &str, key: &str) -> Result<Self, String> {
        let tls = if cert.is_empty() && key.is_empty() {
            None
        } else {
            let mut cfg = cel_tls::server_config(cert.as_bytes(), key.as_bytes())?;
            Arc::make_mut(&mut cfg).alpn_protocols = vec![b"h2".to_vec()];
            Some(TlsAcceptor::from(cfg))
        };
        let tcp = TcpListener::bind(addr.parse::<SocketAddr>().map_err(error)?)
            .await
            .map_err(error)?;
        Ok(Self { tcp, tls })
    }

    async fn accept(
        &self,
        mut tick_rx: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> Result<Server, String> {
        let (tcp, _) = self.tcp.accept().await.map_err(error)?;
        tcp.set_nodelay(true).map_err(error)?;
        let transport: Wire = if let Some(tls) = &self.tls {
            let stream = tls.accept(tcp).await.map_err(error)?;
            require_h2(stream.get_ref().1.alpn_protocol())?;
            Wire::TlsServer(stream)
        } else {
            Wire::Plain(tcp)
        };
        let mut connection = server::Builder::new()
            .initial_window_size(INITIAL_STREAM_WINDOW)
            .initial_connection_window_size(INITIAL_CONN_WINDOW)
            .max_frame_size(MAX_FRAME_SIZE)
            .max_header_list_size(HEAD_LIMIT)
            .max_concurrent_streams(MAX_STREAMS)
            .max_send_buffer_size(SEND_BUFFER)
            .handshake::<_, Bytes>(transport)
            .await
            .map_err(error)?;
        let inbox = Arc::new(ServerInbox {
            state: std::sync::Mutex::new(ServerInboxState {
                queue: VecDeque::with_capacity(16),
                waiters: VecDeque::new(),
                pending_reads: Vec::new(),
                closed: false,
            }),
            notify: Notify::new(),
            driver_notify: Notify::new(),
        });
        let inbox_drv = Arc::clone(&inbox);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let mut in_flight_reads: Vec<ServerReadInFlight> = Vec::new();
            let local_closed = {
                let mut shutdown_fut = Box::pin(shutdown_rx.changed());
                type TickFut = Pin<Box<dyn Future<Output = Option<tokio::sync::watch::Receiver<u64>>> + Send>>;
                let mut tick_fut: Option<TickFut> = tick_rx.take().map(|mut rx| {
                    Box::pin(async move { rx.changed().await.ok().map(|()| rx) }) as _
                });
                let notify_fut = inbox_drv.driver_notify.notified();
                tokio::pin!(notify_fut);
                let mut notify_armed = false;

                poll_fn(|tcx| {
                    loop {
                        if shutdown_fut.as_mut().poll(tcx).is_ready() {
                            return Poll::Ready(true);
                        }

                        // Accept all ready incoming streams from the HTTP/2 connection.
                        let mut conn_closed = false;
                        loop {
                            match connection.poll_accept(tcx) {
                                Poll::Ready(Some(Ok((req, response)))) => {
                                    let (head, stream) = req.into_parts();
                                    let content_length = http_fields::content_length_hint(&head.headers);
                                    let incoming = Incoming {
                                        method: head.method.clone(),
                                        inbox: Arc::clone(&inbox_drv),
                                        request: std::sync::Mutex::new(Some(ServerReadPhase::Body {
                                            head,
                                            stream,
                                            content_length,
                                            pooled: None,
                                            plain: Vec::new(),
                                        })),
                                        response: std::sync::Mutex::new(ResponseState::Pending(response)),
                                    };
                                    let mut expired = Vec::new();
                                    let mut chosen: Option<AcceptWaiter> = None;
                                    let mut rejected: Option<Incoming> = None;
                                    let mut queued = false;
                                    {
                                        let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                                        let now = std::time::Instant::now();
                                        while let Some(w) = guard.waiters.pop_front() {
                                            if w.waiter.is_live(now) {
                                                chosen = Some(w);
                                                break;
                                            }
                                            expired.push(w);
                                        }
                                        if chosen.is_none() {
                                            if guard.queue.len() < MAX_STREAMS as usize {
                                                guard.queue.push_back(incoming);
                                                queued = true;
                                            } else {
                                                rejected = Some(incoming);
                                            }
                                        } else {
                                            rejected = Some(incoming);
                                        }
                                    }
                                    for waiter in expired {
                                        waiter.waiter.finish_expired(Some(waiter.cx));
                                    }
                                    if let Some(mut waiter) = chosen {
                                        let item = rejected.take().unwrap();
                                        let res = waiter.cx.insert_transient(item);
                                        waiter.waiter.finish(res, Some(waiter.cx));
                                    } else if let Some(item) = rejected {
                                        if let ResponseState::Pending(mut responder) = item.response.into_inner().unwrap_or_else(|e| e.into_inner()) {
                                            responder.send_reset(Reason::REFUSED_STREAM);
                                        }
                                    } else if queued {
                                        inbox_drv.notify.notify_one();
                                    }
                                }
                                Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                                    conn_closed = true;
                                    break;
                                }
                                Poll::Pending => break,
                            }
                        }
                        if conn_closed {
                            return Poll::Ready(false);
                        }

                        // Drain newly parked server body reads.
                        {
                            let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                            if !guard.pending_reads.is_empty() {
                                in_flight_reads.append(&mut guard.pending_reads);
                            }
                        }

                        // Poll all in-flight server body reads.
                        let mut read_progressed = false;
                        let mut i = 0;
                        while i < in_flight_reads.len() {
                            let mut released = false;
                            if let Some(res) = in_flight_reads[i].poll_progress(tcx, &mut released) {
                                let req = in_flight_reads.swap_remove(i);
                                req.waiter.finish(res, Some(req.cx));
                                read_progressed = true;
                            } else {
                                if released {
                                    read_progressed = true;
                                }
                                i += 1;
                            }
                        }

                        // Check periodic tick for expired accept waiters and in-flight reads.
                        if let Some(fut) = tick_fut.as_mut() {
                            if let Poll::Ready(next_rx) = fut.as_mut().poll(tcx) {
                                tick_fut = next_rx.map(|mut rx| {
                                    Box::pin(async move { rx.changed().await.ok().map(|()| rx) }) as _
                                });
                                let now = std::time::Instant::now();
                                let expired_waiters = {
                                    let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                                    if guard.waiters.is_empty() {
                                        Vec::new()
                                    } else {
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
                                for waiter in expired_waiters {
                                    waiter.waiter.finish_expired(Some(waiter.cx));
                                }
                                let mut j = 0;
                                while j < in_flight_reads.len() {
                                    if !in_flight_reads[j].waiter.is_live(now) {
                                        let req = in_flight_reads.swap_remove(j);
                                        req.waiter.finish_expired(Some(req.cx));
                                    } else {
                                        j += 1;
                                    }
                                }
                            }
                        }

                        if read_progressed {
                            // Re-poll connection immediately so released flow-control
                            // capacity flushes WINDOW_UPDATE frames without waiting.
                            continue;
                        }

                        if !notify_armed {
                            notify_fut.set(inbox_drv.driver_notify.notified());
                            notify_armed = true;
                        }
                        if notify_fut.as_mut().poll(tcx).is_ready() {
                            notify_armed = false;
                            continue;
                        }
                        let has_more_reads = !inbox_drv
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .pending_reads
                            .is_empty();
                        if has_more_reads {
                            continue;
                        }
                        return Poll::Pending;
                    }
                })
                .await
            };
            let (remaining_waiters, mut remaining_reads) = {
                let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.closed = true;
                (
                    std::mem::take(&mut guard.waiters),
                    std::mem::take(&mut guard.pending_reads),
                )
            };
            in_flight_reads.append(&mut remaining_reads);
            inbox_drv.notify.notify_waiters();
            let err_msg = if local_closed {
                "protocol handle was closed"
            } else {
                "HTTP/2 connection closed"
            };
            for waiter in remaining_waiters {
                waiter.waiter.finish_closed(err_msg, Some(waiter.cx));
            }
            for req in in_flight_reads {
                req.waiter.finish_closed(err_msg, Some(req.cx));
            }
            if local_closed {
                connection.graceful_shutdown();
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    poll_fn(|cx| connection.poll_closed(cx)),
                )
                .await;
            }
        });
        Ok(Server {
            inbox,
            _shutdown: ServerShutdown(shutdown_tx),
        })
    }
}

fn require_h2(alpn: Option<&[u8]>) -> Result<(), String> {
    if alpn == Some(b"h2") {
        Ok(())
    } else {
        Err("TLS peer did not negotiate h2".into())
    }
}

enum InFlightPhase {
    AwaitingHead(client::ResponseFuture),
    AwaitingBody {
        head: http::response::Parts,
        stream: RecvStream,
        content_length: Option<usize>,
        pooled: Option<Arc<Vec<u8>>>,
        plain: Vec<u8>,
    },
    AwaitingTrailers {
        head: http::response::Parts,
        stream: RecvStream,
        body: SharedBytes,
    },
    Done,
}

struct ClientInFlight {
    waiter: super::ProtoWaiter,
    cx: Context,
    method: Method,
    limit: usize,
    remaining_send: Option<(SendStream<Bytes>, Bytes)>,
    phase: InFlightPhase,
}

impl ClientInFlight {
    fn poll_progress(&mut self, tcx: &mut std::task::Context<'_>) -> Option<Result<Value, String>> {
        if let Some((ref mut send, ref mut body)) = self.remaining_send {
            while !body.is_empty() {
                send.reserve_capacity(body.len());
                match send.poll_capacity(tcx) {
                    Poll::Ready(Some(Ok(cap))) if cap > 0 => {
                        let chunk = body.split_to(cap.min(body.len()));
                        if send.send_data(chunk, body.is_empty()).is_err() {
                            self.remaining_send = None;
                            break;
                        }
                    }
                    Poll::Ready(Some(Ok(_))) | Poll::Pending => break,
                    Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                        self.remaining_send = None;
                        break;
                    }
                }
            }
            if let Some((_, ref body)) = self.remaining_send {
                if body.is_empty() {
                    self.remaining_send = None;
                }
            }
        }
        loop {
            match &mut self.phase {
                InFlightPhase::AwaitingHead(reply) => match Pin::new(reply).poll(tcx) {
                    Poll::Ready(Ok(resp)) => {
                        let (head, stream) = resp.into_parts();
                        if stream.is_end_stream() {
                            let res = http_fields::check_body(
                                &head.headers,
                                0,
                                Some((&self.method, head.status)),
                            )
                            .map(|()| {
                                http_fields::response(head.status, &head.headers, SharedBytes::new())
                            });
                            self.phase = InFlightPhase::Done;
                            return Some(res);
                        }
                        let content_length = http_fields::content_length_hint(&head.headers);
                        self.phase = InFlightPhase::AwaitingBody {
                            head,
                            stream,
                            content_length,
                            pooled: None,
                            plain: Vec::new(),
                        };
                    }
                    Poll::Ready(Err(e)) => {
                        self.phase = InFlightPhase::Done;
                        return Some(Err(error(e)));
                    }
                    Poll::Pending => return None,
                },
                InFlightPhase::AwaitingBody {
                    stream,
                    content_length,
                    pooled,
                    plain,
                    ..
                } => loop {
                    match stream.poll_data(tcx) {
                        Poll::Ready(Some(Ok(chunk))) => {
                            let cur_len = pooled.as_ref().map_or(plain.len(), |p| p.len());
                            if chunk.len() > self.limit - cur_len {
                                self.phase = InFlightPhase::Done;
                                return Some(Err(
                                    "HTTP/2 received body exceeds the byte limit".into(),
                                ));
                            }
                            let chunk_len = chunk.len();
                            let ended = stream.is_end_stream();
                            if cur_len == 0 && ended {
                                let body = if chunk_len <= 4096 {
                                    SharedBytes::from_slice_pooled(&chunk)
                                } else {
                                    SharedBytes::from_owner(chunk)
                                };
                                if let Err(e) = stream.flow_control().release_capacity(chunk_len) {
                                    self.phase = InFlightPhase::Done;
                                    return Some(Err(error(e)));
                                }
                                let InFlightPhase::AwaitingBody { head, .. } =
                                    std::mem::replace(&mut self.phase, InFlightPhase::Done)
                                else {
                                    unreachable!()
                                };
                                let res = http_fields::check_body(
                                    &head.headers,
                                    body.len(),
                                    Some((&self.method, head.status)),
                                )
                                .map(|()| http_fields::response(head.status, &head.headers, body));
                                return Some(res);
                            }
                            if cur_len == 0 {
                                let hint = content_length
                                    .unwrap_or(1024 * 1024)
                                    .min(self.limit)
                                    .min(4 * 1024 * 1024);
                                if hint > 65536 && hint <= 4 * 1024 * 1024 {
                                    *pooled = Some(SharedBytes::take_large_buf(hint));
                                } else if hint > 0 {
                                    plain.reserve(hint);
                                }
                            }
                            if let Some(p) = pooled.as_mut() {
                                Arc::get_mut(p).unwrap().extend_from_slice(&chunk);
                            } else {
                                plain.extend_from_slice(&chunk);
                            }
                            if let Err(e) = stream.flow_control().release_capacity(chunk_len) {
                                self.phase = InFlightPhase::Done;
                                return Some(Err(error(e)));
                            }
                            if ended {
                                let InFlightPhase::AwaitingBody { head, pooled, plain, .. } =
                                    std::mem::replace(&mut self.phase, InFlightPhase::Done)
                                else {
                                    unreachable!()
                                };
                                let body = if let Some(p) = pooled {
                                    SharedBytes::from_large_pooled(p)
                                } else {
                                    SharedBytes::from_vec(plain)
                                };
                                let res = http_fields::check_body(
                                    &head.headers,
                                    body.len(),
                                    Some((&self.method, head.status)),
                                )
                                .map(|()| http_fields::response(head.status, &head.headers, body));
                                return Some(res);
                            }
                        }
                        Poll::Ready(Some(Err(e))) => {
                            self.phase = InFlightPhase::Done;
                            return Some(Err(error(e)));
                        }
                        Poll::Ready(None) => {
                            let InFlightPhase::AwaitingBody {
                                head,
                                stream,
                                pooled,
                                plain,
                                ..
                            } = std::mem::replace(&mut self.phase, InFlightPhase::Done)
                            else {
                                unreachable!()
                            };
                            let body = if let Some(p) = pooled {
                                SharedBytes::from_large_pooled(p)
                            } else {
                                SharedBytes::from_vec(plain)
                            };
                            self.phase = InFlightPhase::AwaitingTrailers { head, stream, body };
                            break;
                        }
                        Poll::Pending => return None,
                    }
                },
                InFlightPhase::AwaitingTrailers { stream, .. } => {
                    match stream.poll_trailers(tcx) {
                        Poll::Ready(Ok(_)) => {
                            let InFlightPhase::AwaitingTrailers { head, body, .. } =
                                std::mem::replace(&mut self.phase, InFlightPhase::Done)
                            else {
                                unreachable!()
                            };
                            let res = http_fields::check_body(
                                &head.headers,
                                body.len(),
                                Some((&self.method, head.status)),
                            )
                            .map(|()| http_fields::response(head.status, &head.headers, body));
                            return Some(res);
                        }
                        Poll::Ready(Err(e)) => {
                            self.phase = InFlightPhase::Done;
                            return Some(Err(error(e)));
                        }
                        Poll::Pending => return None,
                    }
                }
                InFlightPhase::Done => return None,
            }
        }
    }
}

struct ClientInboxState {
    pending: Vec<ClientInFlight>,
    closed: bool,
}

struct ClientInbox {
    state: std::sync::Mutex<ClientInboxState>,
    notify: Notify,
}

struct ClientShutdown(tokio::sync::watch::Sender<bool>);
impl Drop for ClientShutdown {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

struct Client {
    sender: client::SendRequest<Bytes>,
    inbox: Arc<ClientInbox>,
    _shutdown: ClientShutdown,
}
struct ServerShutdown(tokio::sync::watch::Sender<bool>);
impl Drop for ServerShutdown {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}
struct AcceptWaiter {
    waiter: super::ProtoWaiter,
    cx: Context,
}
enum ServerReadPhase {
    Body {
        head: http::request::Parts,
        stream: RecvStream,
        content_length: Option<usize>,
        pooled: Option<Arc<Vec<u8>>>,
        plain: Vec<u8>,
    },
    Trailers {
        head: http::request::Parts,
        stream: RecvStream,
        body: SharedBytes,
    },
    Done,
}
impl ServerReadPhase {
    fn poll_step(
        &mut self,
        limit: usize,
        tcx: &mut std::task::Context<'_>,
        released: &mut bool,
    ) -> Option<Result<Value, String>> {
        loop {
            match self {
                ServerReadPhase::Body {
                    stream,
                    content_length,
                    pooled,
                    plain,
                    ..
                } => {
                    if pooled.is_none() && plain.is_empty() && stream.is_end_stream() {
                        let ServerReadPhase::Body { head, .. } =
                            std::mem::replace(self, ServerReadPhase::Done)
                        else {
                            unreachable!()
                        };
                        let res = http_fields::check_body(&head.headers, 0, None)
                            .map(|()| http_fields::request(&head.method, &head.uri, &head.headers, SharedBytes::default()));
                        return Some(res);
                    }
                    loop {
                        match stream.poll_data(tcx) {
                            Poll::Ready(Some(Ok(chunk))) => {
                                let cur_len = pooled.as_ref().map_or(plain.len(), |p| p.len());
                                if chunk.len() > limit - cur_len {
                                    *self = ServerReadPhase::Done;
                                    return Some(Err(
                                        "HTTP/2 received body exceeds the byte limit".into(),
                                    ));
                                }
                                let chunk_len = chunk.len();
                                let ended = stream.is_end_stream();
                                if cur_len == 0 && ended {
                                    let body = if chunk_len <= 4096 {
                                        SharedBytes::from_slice_pooled(&chunk)
                                    } else {
                                        SharedBytes::from_owner(chunk)
                                    };
                                    if let Err(e) = stream.flow_control().release_capacity(chunk_len) {
                                        *self = ServerReadPhase::Done;
                                        return Some(Err(error(e)));
                                    }
                                    *released = true;
                                    let ServerReadPhase::Body { head, .. } =
                                        std::mem::replace(self, ServerReadPhase::Done)
                                    else {
                                        unreachable!()
                                    };
                                    let res = http_fields::check_body(&head.headers, body.len(), None)
                                        .map(|()| http_fields::request(&head.method, &head.uri, &head.headers, body));
                                    return Some(res);
                                }
                                if cur_len == 0 {
                                    let hint = content_length
                                        .unwrap_or(1024 * 1024)
                                        .min(limit)
                                        .min(4 * 1024 * 1024);
                                    if hint > 65536 && hint <= 4 * 1024 * 1024 {
                                        *pooled = Some(SharedBytes::take_large_buf(hint));
                                    } else if hint > 0 {
                                        plain.reserve(hint);
                                    }
                                }
                                if let Some(p) = pooled.as_mut() {
                                    Arc::get_mut(p).unwrap().extend_from_slice(&chunk);
                                } else {
                                    plain.extend_from_slice(&chunk);
                                }
                                if let Err(e) = stream.flow_control().release_capacity(chunk_len) {
                                    *self = ServerReadPhase::Done;
                                    return Some(Err(error(e)));
                                }
                                *released = true;
                                if ended {
                                    let ServerReadPhase::Body { head, pooled, plain, .. } =
                                        std::mem::replace(self, ServerReadPhase::Done)
                                    else {
                                        unreachable!()
                                    };
                                    let body = if let Some(p) = pooled {
                                        SharedBytes::from_large_pooled(p)
                                    } else {
                                        SharedBytes::from_vec(plain)
                                    };
                                    let res = http_fields::check_body(&head.headers, body.len(), None)
                                        .map(|()| http_fields::request(&head.method, &head.uri, &head.headers, body));
                                    return Some(res);
                                }
                            }
                            Poll::Ready(Some(Err(e))) => {
                                *self = ServerReadPhase::Done;
                                return Some(Err(error(e)));
                            }
                            Poll::Ready(None) => {
                                let ServerReadPhase::Body {
                                    head,
                                    stream,
                                    pooled,
                                    plain,
                                    ..
                                } = std::mem::replace(self, ServerReadPhase::Done)
                                else {
                                    unreachable!()
                                };
                                let body = if let Some(p) = pooled {
                                    SharedBytes::from_large_pooled(p)
                                } else {
                                    SharedBytes::from_vec(plain)
                                };
                                *self = ServerReadPhase::Trailers { head, stream, body };
                                break;
                            }
                            Poll::Pending => return None,
                        }
                    }
                }
                ServerReadPhase::Trailers { stream, .. } => match stream.poll_trailers(tcx) {
                    Poll::Ready(Ok(_)) => {
                        let ServerReadPhase::Trailers { head, body, .. } =
                            std::mem::replace(self, ServerReadPhase::Done)
                        else {
                            unreachable!()
                        };
                        let res = http_fields::check_body(&head.headers, body.len(), None)
                            .map(|()| http_fields::request(&head.method, &head.uri, &head.headers, body));
                        return Some(res);
                    }
                    Poll::Ready(Err(e)) => {
                        *self = ServerReadPhase::Done;
                        return Some(Err(error(e)));
                    }
                    Poll::Pending => return None,
                },
                ServerReadPhase::Done => return None,
            }
        }
    }
}

struct ServerReadInFlight {
    waiter: super::ProtoWaiter,
    cx: Context,
    limit: usize,
    phase: ServerReadPhase,
}
impl ServerReadInFlight {
    #[inline]
    fn poll_progress(&mut self, tcx: &mut std::task::Context<'_>, released: &mut bool) -> Option<Result<Value, String>> {
        self.phase.poll_step(self.limit, tcx, released)
    }
}
struct ServerInboxState {
    queue: VecDeque<Incoming>,
    waiters: VecDeque<AcceptWaiter>,
    pending_reads: Vec<ServerReadInFlight>,
    closed: bool,
}
struct ServerInbox {
    state: std::sync::Mutex<ServerInboxState>,
    notify: Notify,
    driver_notify: Notify,
}
struct Server {
    inbox: Arc<ServerInbox>,
    _shutdown: ServerShutdown,
}
impl Server {
    async fn recv(&self) -> Option<Incoming> {
        loop {
            let notified = self.inbox.notify.notified();
            {
                let mut guard = self.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(item) = guard.queue.pop_front() {
                    return Some(item);
                }
                if guard.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}
enum ResponseState {
    Pending(server::SendResponse<Bytes>),
    Flushing(SendStream<Bytes>, Bytes),
    Done,
}
struct Incoming {
    method: Method,
    inbox: Arc<ServerInbox>,
    request: std::sync::Mutex<Option<ServerReadPhase>>,
    response: std::sync::Mutex<ResponseState>,
}

impl Client {
    async fn connect(
        addr: &str,
        name: &str,
        ca: &str,
        tick_rx: Option<tokio::sync::watch::Receiver<u64>>,
    ) -> Result<Self, String> {
        if name.is_empty() && !ca.is_empty() {
            return Err("TLS CA requires a server name".into());
        }
        let tcp = TcpStream::connect(addr.parse::<SocketAddr>().map_err(error)?)
            .await
            .map_err(error)?;
        tcp.set_nodelay(true).map_err(error)?;
        let transport: Wire = if name.is_empty() {
            Wire::Plain(tcp)
        } else {
            let mut cfg = if ca.is_empty() {
                cel_tls::client_config_public()?
            } else {
                cel_tls::client_config_with_ca(ca.as_bytes())?
            };
            Arc::make_mut(&mut cfg).alpn_protocols = vec![b"h2".to_vec()];
            let stream = TlsConnector::from(cfg)
                .connect(cel_tls::server_name(name)?, tcp)
                .await
                .map_err(error)?;
            require_h2(stream.get_ref().1.alpn_protocol())?;
            Wire::TlsClient(stream)
        };
        let (sender, connection) = client::Builder::new()
            .initial_window_size(INITIAL_STREAM_WINDOW)
            .initial_connection_window_size(INITIAL_CONN_WINDOW)
            .max_frame_size(MAX_FRAME_SIZE)
            .max_header_list_size(HEAD_LIMIT)
            .max_send_buffer_size(SEND_BUFFER)
            .enable_push(false)
            .handshake::<_, Bytes>(transport)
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
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            let mut connection = Box::pin(connection);
            let mut in_flight: Vec<ClientInFlight> = Vec::new();
            let mut shutdown_fut = Box::pin(async move {
                let _ = shutdown_rx.wait_for(|v| *v).await;
            });
            let mut tick_fut: Option<Pin<Box<dyn Future<Output = bool> + Send>>> = None;
            let mut notify_fut = Box::pin(inbox_drv.notify.notified());
            let mut notify_armed = false;

            let _ = poll_fn(|tcx| {
                if shutdown_fut.as_mut().poll(tcx).is_ready() {
                    let mut all = std::mem::take(&mut in_flight);
                    {
                        let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.closed = true;
                        all.append(&mut guard.pending);
                    }
                    for req in all {
                        req.waiter.finish_closed("protocol handle was closed", Some(req.cx));
                    }
                    return Poll::Ready(());
                }

                let mut conn_done = connection.as_mut().poll(tcx).is_ready();

                loop {
                    let mut progressed = false;
                    {
                        let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                        if !guard.pending.is_empty() {
                            in_flight.append(&mut guard.pending);
                            progressed = true;
                        }
                    }

                    let mut i = 0;
                    while i < in_flight.len() {
                        if let Some(res) = in_flight[i].poll_progress(tcx) {
                            let req = in_flight.swap_remove(i);
                            req.waiter.finish(res, Some(req.cx));
                            progressed = true;
                        } else {
                            i += 1;
                        }
                    }

                    if progressed && !conn_done {
                        conn_done = connection.as_mut().poll(tcx).is_ready();
                    }

                    if conn_done {
                        let mut all = std::mem::take(&mut in_flight);
                        {
                            let mut guard =
                                inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.closed = true;
                            all.append(&mut guard.pending);
                        }
                        for req in all {
                            req.waiter.finish_closed("HTTP/2 connection closed", Some(req.cx));
                        }
                        return Poll::Ready(());
                    }

                    if !in_flight.is_empty() {
                        if tick_fut.is_none() {
                            if let Some(ref rx) = tick_rx {
                                let mut rx_clone = rx.clone();
                                tick_fut = Some(Box::pin(async move { rx_clone.changed().await.is_ok() }));
                            }
                        }
                        if let Some(tf) = tick_fut.as_mut() {
                            if let Poll::Ready(ok) = tf.as_mut().poll(tcx) {
                                tick_fut = None;
                                if ok {
                                    // Re-subscribe on next tick via hub's watch.
                                }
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
                    // Re-check pending after arming notify to avoid lost wakeups.
                    let has_more = !inbox_drv
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending
                        .is_empty();
                    if has_more {
                        continue;
                    }
                    // Poll connection once more in case poll_progress wrote data/window updates.
                    if connection.as_mut().poll(tcx).is_ready() {
                        let mut all = std::mem::take(&mut in_flight);
                        {
                            let mut guard =
                                inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.closed = true;
                            all.append(&mut guard.pending);
                        }
                        for req in all {
                            req.waiter.finish_closed("HTTP/2 connection closed", Some(req.cx));
                        }
                        return Poll::Ready(());
                    }
                    return Poll::Pending;
                }
            })
            .await;
        });
        Ok(Self {
            sender,
            inbox,
            _shutdown: ClientShutdown(shutdown_tx),
        })
    }

    async fn request(
        &self,
        request: Request<()>,
        body: Bytes,
        limit: usize,
    ) -> Result<(http::response::Parts, SharedBytes), String> {
        if body.len() > limit {
            return Err("HTTP/2 request body exceeds the byte limit".into());
        }
        http_fields::check_body(request.headers(), body.len(), None)?;
        let method = request.method().clone();
        let mut sender = self.sender.clone().ready().await.map_err(error)?;
        let (reply, send) = sender
            .send_request(request, body.is_empty())
            .map_err(error)?;
        // Read and write concurrently. The peer may start responding while
        // the request still waits for its next window update.
        let receive = async {
            let (head, stream) = reply.await.map_err(error)?.into_parts();
            let hint = http_fields::content_length_hint(&head.headers);
            let body = receive_body(stream, limit, hint).await?;
            http_fields::check_body(&head.headers, body.len(), Some((&method, head.status)))?;
            Ok((head, body))
        };
        if body.is_empty() {
            return receive.await;
        }
        tokio::pin!(receive);
        // A final response is authoritative even when the peer closes the upload
        // window or sends RST_STREAM(NO_ERROR) before the request body finishes.
        tokio::select! {
            biased;
            reply = &mut receive => reply,
            _ = send_body(send, body) => receive.await,
        }
    }
}

async fn send_body(mut stream: SendStream<Bytes>, mut body: Bytes) -> Result<(), String> {
    while !body.is_empty() {
        stream.reserve_capacity(body.len());
        let available = poll_fn(|cx| stream.poll_capacity(cx))
            .await
            .ok_or("HTTP/2 stream closed during write")?
            .map_err(error)?;
        if available == 0 {
            continue;
        }
        let chunk = body.split_to(available.min(body.len()));
        stream.send_data(chunk, body.is_empty()).map_err(error)?;
    }
    Ok(())
}

async fn receive_body(
    mut stream: RecvStream,
    limit: usize,
    content_length: Option<usize>,
) -> Result<SharedBytes, String> {
    if stream.is_end_stream() {
        return Ok(SharedBytes::new());
    }
    let mut pooled: Option<Arc<Vec<u8>>> = None;
    let mut data: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.data().await {
        let chunk = chunk.map_err(error)?;
        let cur_len = pooled.as_ref().map_or(data.len(), |p| p.len());
        if chunk.len() > limit - cur_len {
            return Err("HTTP/2 received body exceeds the byte limit".into());
        }
        let chunk_len = chunk.len();
        let ended = stream.is_end_stream();
        if cur_len == 0 && ended {
            let out = if chunk_len <= 4096 {
                SharedBytes::from_slice_pooled(&chunk)
            } else {
                SharedBytes::from_owner(chunk)
            };
            stream
                .flow_control()
                .release_capacity(chunk_len)
                .map_err(error)?;
            return Ok(out);
        }
        if cur_len == 0 {
            let hint = content_length
                .unwrap_or(1024 * 1024)
                .min(limit)
                .min(4 * 1024 * 1024);
            if hint > 65536 && hint <= 4 * 1024 * 1024 {
                pooled = Some(SharedBytes::take_large_buf(hint));
            } else if hint > 0 {
                data.reserve(hint);
            }
        }
        if let Some(p) = pooled.as_mut() {
            Arc::get_mut(p).unwrap().extend_from_slice(&chunk);
        } else {
            data.extend_from_slice(&chunk);
        }
        stream
            .flow_control()
            .release_capacity(chunk_len)
            .map_err(error)?;
        if ended {
            return if let Some(p) = pooled {
                Ok(SharedBytes::from_large_pooled(p))
            } else {
                Ok(SharedBytes::from_vec(data))
            };
        }
    }
    stream.trailers().await.map_err(error)?;
    if let Some(p) = pooled {
        Ok(SharedBytes::from_large_pooled(p))
    } else {
        Ok(SharedBytes::from_vec(data))
    }
}

fn request_head(method: &str, uri: &str, headers: HeaderMap) -> Result<Request<()>, String> {
    let uri: Uri = uri.parse().map_err(error)?;
    if uri.scheme().is_none() || uri.authority().is_none() {
        return Err("HTTP/2 request needs an absolute URI".into());
    }
    let mut request = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).map_err(error)?)
        .uri(uri)
        .version(http::Version::HTTP_2)
        .body(())
        .map_err(error)?;
    *request.headers_mut() = headers;
    Ok(request)
}

impl Incoming {
    async fn read(&self, limit: usize) -> Result<Value, String> {
        let mut phase = self
            .request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or("HTTP/2 request body already consumed")?;
        poll_fn(|tcx| {
            let mut released = false;
            let out = phase.poll_step(limit, tcx, &mut released);
            if released {
                self.inbox.driver_notify.notify_one();
            }
            match out {
                Some(res) => Poll::Ready(res),
                None => Poll::Pending,
            }
        })
        .await
    }

    fn try_read_sync(&self, limit: usize) -> Option<Result<Value, String>> {
        let mut guard = self.request.lock().unwrap_or_else(|e| e.into_inner());
        let Some(phase) = guard.as_mut() else {
            return Some(Err("HTTP/2 request body already consumed".into()));
        };
        let waker = std::task::Waker::noop();
        let mut tcx = std::task::Context::from_waker(waker);
        let mut released = false;
        let out = phase.poll_step(limit, &mut tcx, &mut released);
        if out.is_some() {
            *guard = None;
        }
        drop(guard);
        if released {
            self.inbox.driver_notify.notify_one();
        }
        out
    }

    fn try_respond_sync(
        &self,
        status: StatusCode,
        headers: HeaderMap,
        mut body: Bytes,
    ) -> Option<Result<(), String>> {
        let mut guard = self.response.lock().unwrap_or_else(|e| e.into_inner());
        let state = std::mem::replace(&mut *guard, ResponseState::Done);
        let mut stream = match state {
            ResponseState::Pending(mut responder) => {
                let mut reply = match Response::builder()
                    .status(status)
                    .version(http::Version::HTTP_2)
                    .body(())
                {
                    Ok(r) => r,
                    Err(e) => return Some(Err(error(e))),
                };
                *reply.headers_mut() = headers;
                match responder.send_response(reply, body.is_empty()) {
                    Ok(s) => s,
                    Err(e) => return Some(Err(error(e))),
                }
            }
            ResponseState::Flushing(s, rem) => {
                body = rem;
                s
            }
            ResponseState::Done => return Some(Err("HTTP/2 request already answered".into())),
        };
        if body.is_empty() {
            return Some(Ok(()));
        }
        let waker = std::task::Waker::noop();
        let mut tcx = std::task::Context::from_waker(waker);
        while !body.is_empty() {
            stream.reserve_capacity(body.len());
            match stream.poll_capacity(&mut tcx) {
                std::task::Poll::Ready(Some(Ok(cap))) if cap > 0 => {
                    let chunk = body.split_to(cap.min(body.len()));
                    if let Err(e) = stream.send_data(chunk, body.is_empty()) {
                        return Some(Err(error(e)));
                    }
                }
                std::task::Poll::Ready(Some(Ok(_))) | std::task::Poll::Pending => {
                    *guard = ResponseState::Flushing(stream, body);
                    return None;
                }
                std::task::Poll::Ready(Some(Err(e))) => return Some(Err(error(e))),
                std::task::Poll::Ready(None) => {
                    return Some(Err("HTTP/2 peer closed the stream".into()));
                }
            }
        }
        Some(Ok(()))
    }

    async fn respond(
        &self,
        status: StatusCode,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<(), String> {
        let state = {
            let mut guard = self.response.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *guard, ResponseState::Done)
        };
        match state {
            ResponseState::Pending(mut responder) => {
                let mut reply = Response::builder()
                    .status(status)
                    .version(http::Version::HTTP_2)
                    .body(())
                    .map_err(error)?;
                *reply.headers_mut() = headers;
                let stream = responder
                    .send_response(reply, body.is_empty())
                    .map_err(error)?;
                send_body(stream, body).await
            }
            ResponseState::Flushing(stream, rem) => send_body(stream, rem).await,
            ResponseState::Done => Err("HTTP/2 request already answered".into()),
        }
    }
}

pub(super) fn try_park_accept_waiter(
    mut cx: Context,
    args: &[Value],
    waiter: super::ProtoWaiter,
) -> Result<super::ParkOutcome, ()> {
    let [Value::U64(id)] = args else {
        return Err(());
    };
    let Ok(server) = cx.get::<Server>(*id) else {
        return Err(());
    };
    let mut guard = server.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(incoming) = guard.queue.pop_front() {
        drop(guard);
        let res = cx.insert_transient(incoming);
        if res.is_ok() {
            cx.publish();
        }
        return Ok(super::ParkOutcome::Immediate(res));
    }
    if guard.closed {
        drop(guard);
        return Ok(super::ParkOutcome::Immediate(Err(
            "HTTP/2 connection closed".into(),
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
) -> Result<(), (Context, super::Job)> {
    // Keep millisecond-exact sleep for short deadlines (< 60ms).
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
    if let Some(incoming) = guard.queue.pop_front() {
        drop(guard);
        let res = cx.insert_transient(incoming);
        hub.finish_job(job, res, Some(cx));
        return Ok(());
    }
    if guard.closed {
        drop(guard);
        hub.finish_job(job, Err("HTTP/2 connection closed".into()), None);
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

pub(super) fn try_park_read_request_waiter(
    cx: Context,
    args: &[Value],
    waiter: super::ProtoWaiter,
) -> Result<super::ParkOutcome, ()> {
    let [Value::U64(id)] = args else {
        return Err(());
    };
    let Ok(incoming) = cx.get::<Incoming>(*id) else {
        return Err(());
    };
    let phase = {
        let mut guard = incoming.request.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    let Some(phase) = phase else {
        return Ok(super::ParkOutcome::Immediate(Err(
            "HTTP/2 request body already consumed".into(),
        )));
    };
    let limit = cx.limit();
    let mut in_flight = ServerReadInFlight {
        waiter,
        cx,
        limit,
        phase,
    };
    let waker = std::task::Waker::noop();
    let mut tcx = std::task::Context::from_waker(waker);
    let mut released = false;
    if let Some(res) = in_flight.poll_progress(&mut tcx, &mut released) {
        if released {
            incoming.inbox.driver_notify.notify_one();
        }
        return Ok(super::ParkOutcome::Immediate(res));
    }
    let mut guard = incoming.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed {
        drop(guard);
        return Ok(super::ParkOutcome::Immediate(Err(
            "HTTP/2 connection closed".into(),
        )));
    }
    guard.pending_reads.push(in_flight);
    drop(guard);
    incoming.inbox.driver_notify.notify_one();
    Ok(super::ParkOutcome::Parked)
}

#[allow(clippy::result_large_err)]
pub(super) fn try_park_read_request(
    cx: Context,
    args: &[Value],
    hub: Arc<super::ProtocolHub>,
    shared: Arc<super::Shared>,
    job: super::Job,
    active: super::ActiveOpGuard,
) -> Result<(), (Context, super::Job)> {
    if !job.unbounded_accept
        && job.deadline < std::time::Instant::now() + std::time::Duration::from_millis(60)
    {
        return Err((cx, job));
    }
    let [Value::U64(id)] = args else {
        return Err((cx, job));
    };
    let Ok(incoming) = cx.get::<Incoming>(*id) else {
        return Err((cx, job));
    };
    let phase = {
        let mut guard = incoming.request.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    let Some(phase) = phase else {
        hub.finish_job(job, Err("HTTP/2 request body already consumed".into()), Some(cx));
        return Ok(());
    };
    let limit = cx.limit();
    let mut in_flight = ServerReadInFlight {
        waiter: super::ProtoWaiter::Job {
            hub,
            shared,
            job,
            _active: active,
        },
        cx,
        limit,
        phase,
    };
    let waker = std::task::Waker::noop();
    let mut tcx = std::task::Context::from_waker(waker);
    let mut released = false;
    if let Some(res) = in_flight.poll_progress(&mut tcx, &mut released) {
        if released {
            incoming.inbox.driver_notify.notify_one();
        }
        in_flight.waiter.finish(res, Some(in_flight.cx));
        return Ok(());
    }
    let mut guard = incoming.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.closed {
        drop(guard);
        in_flight
            .waiter
            .finish_closed("HTTP/2 connection closed", Some(in_flight.cx));
        return Ok(());
    }
    guard.pending_reads.push(in_flight);
    drop(guard);
    incoming.inbox.driver_notify.notify_one();
    Ok(())
}

pub(super) struct StartedRequest {
    pub(super) client_id: u64,
    method: Method,
    reply: client::ResponseFuture,
    remaining_send: Option<(SendStream<Bytes>, Bytes)>,
    limit: usize,
}

impl StartedRequest {
    pub(super) async fn finish(self) -> Result<Value, String> {
        let Self {
            method,
            reply,
            remaining_send,
            limit,
            ..
        } = self;
        let receive = async {
            let (head, stream) = reply.await.map_err(error)?.into_parts();
            let hint = http_fields::content_length_hint(&head.headers);
            let body = receive_body(stream, limit, hint).await?;
            http_fields::check_body(&head.headers, body.len(), Some((&method, head.status)))?;
            Ok(http_fields::response(head.status, &head.headers, body))
        };
        let Some((send, body)) = remaining_send else {
            return receive.await;
        };
        tokio::pin!(receive);
        tokio::select! {
            biased;
            reply = &mut receive => reply,
            _ = send_body(send, body) => receive.await,
        }
    }
}

pub(super) enum StartRequestOutcome {
    Started(StartedRequest),
    Finished(Result<Value, String>),
    Defer(Vec<Value>),
}

pub(super) fn try_start_request(cx: &Context, args: Vec<Value>) -> StartRequestOutcome {
    let [Value::U64(id), Value::Text(_), Value::Text(_), _, Value::Bytes(_)] = args.as_slice()
    else {
        return StartRequestOutcome::Finished(Err("invalid HTTP/2 request arguments".into()));
    };
    let client = match cx.get::<Client>(*id) {
        Ok(c) => c,
        Err(e) => return StartRequestOutcome::Finished(Err(e)),
    };
    try_start_request_with_client(cx, &client, args)
}

fn try_start_request_with_client(
    cx: &Context,
    client: &Client,
    args: Vec<Value>,
) -> StartRequestOutcome {
    let [Value::U64(id), Value::Text(_), Value::Text(_), _, Value::Bytes(_)] = args.as_slice()
    else {
        return StartRequestOutcome::Finished(Err("invalid HTTP/2 request arguments".into()));
    };
    let client_id = *id;
    let mut sender = client.sender.clone();
    let waker = std::task::Waker::noop();
    let mut tcx = std::task::Context::from_waker(waker);
    match sender.poll_ready(&mut tcx) {
        std::task::Poll::Ready(Ok(())) => {}
        std::task::Poll::Ready(Err(e)) => return StartRequestOutcome::Finished(Err(error(e))),
        std::task::Poll::Pending => return StartRequestOutcome::Defer(args),
    }
    let Ok([_, Value::Text(method), Value::Text(uri), headers, Value::Bytes(body)]) =
        <[Value; 5]>::try_from(args)
    else {
        unreachable!()
    };
    let limit = cx.limit();
    if body.len() > limit {
        return StartRequestOutcome::Finished(Err(
            "HTTP/2 request body exceeds the byte limit".into(),
        ));
    }
    let headers = match http_fields::headers(headers) {
        Ok(h) => h,
        Err(e) => return StartRequestOutcome::Finished(Err(e)),
    };
    let head = match request_head(&method, &uri, headers) {
        Ok(h) => h,
        Err(e) => return StartRequestOutcome::Finished(Err(e)),
    };
    if let Err(e) = http_fields::check_body(head.headers(), body.len(), None) {
        return StartRequestOutcome::Finished(Err(e));
    }
    let req_method = head.method().clone();
    let mut payload = shared_to_h2_bytes(body);
    let (reply, mut send) = match sender.send_request(head, payload.is_empty()) {
        Ok(pair) => pair,
        Err(e) => return StartRequestOutcome::Finished(Err(error(e))),
    };
    let mut remaining_send = None;
    if !payload.is_empty() {
        while !payload.is_empty() {
            send.reserve_capacity(payload.len());
            match send.poll_capacity(&mut tcx) {
                std::task::Poll::Ready(Some(Ok(cap))) if cap > 0 => {
                    let chunk = payload.split_to(cap.min(payload.len()));
                    if let Err(e) = send.send_data(chunk, payload.is_empty()) {
                        return StartRequestOutcome::Finished(Err(error(e)));
                    }
                }
                std::task::Poll::Ready(Some(Ok(_))) | std::task::Poll::Pending => {
                    remaining_send = Some((send, payload));
                    break;
                }
                std::task::Poll::Ready(Some(Err(e))) => {
                    return StartRequestOutcome::Finished(Err(error(e)));
                }
                std::task::Poll::Ready(None) => {
                    // Peer closed upload early; still await final response.
                    break;
                }
            }
        }
    }
    StartRequestOutcome::Started(StartedRequest {
        client_id,
        method: req_method,
        reply,
        remaining_send,
        limit,
    })
}

fn try_start_request_ref(
    cx: &Context,
    client: &Client,
    args: &[Value],
) -> Result<Option<StartedRequest>, Result<Value, String>> {
    let [Value::U64(id), Value::Text(method), Value::Text(uri), headers, Value::Bytes(body)] = args
    else {
        return Err(Err("invalid HTTP/2 request arguments".into()));
    };
    let client_id = *id;
    let mut sender = client.sender.clone();
    let waker = std::task::Waker::noop();
    let mut tcx = std::task::Context::from_waker(waker);
    match sender.poll_ready(&mut tcx) {
        std::task::Poll::Ready(Ok(())) => {}
        std::task::Poll::Ready(Err(e)) => return Err(Err(error(e))),
        std::task::Poll::Pending => return Ok(None),
    }
    let limit = cx.limit();
    if body.len() > limit {
        return Err(Err("HTTP/2 request body exceeds the byte limit".into()));
    }
    let headers = match http_fields::headers_ref(headers) {
        Ok(h) => h,
        Err(e) => return Err(Err(e)),
    };
    let head = match request_head(method, uri, headers) {
        Ok(h) => h,
        Err(e) => return Err(Err(e)),
    };
    if let Err(e) = http_fields::check_body(head.headers(), body.len(), None) {
        return Err(Err(e));
    }
    let req_method = head.method().clone();
    let mut payload = shared_to_h2_bytes(body.clone());
    let (reply, mut send) = match sender.send_request(head, payload.is_empty()) {
        Ok(pair) => pair,
        Err(e) => return Err(Err(error(e))),
    };
    let mut remaining_send = None;
    if !payload.is_empty() {
        while !payload.is_empty() {
            send.reserve_capacity(payload.len());
            match send.poll_capacity(&mut tcx) {
                std::task::Poll::Ready(Some(Ok(cap))) if cap > 0 => {
                    let chunk = payload.split_to(cap.min(payload.len()));
                    if let Err(e) = send.send_data(chunk, payload.is_empty()) {
                        return Err(Err(error(e)));
                    }
                }
                std::task::Poll::Ready(Some(Ok(_))) | std::task::Poll::Pending => {
                    remaining_send = Some((send, payload));
                    break;
                }
                std::task::Poll::Ready(Some(Err(e))) => {
                    return Err(Err(error(e)));
                }
                std::task::Poll::Ready(None) => {
                    break;
                }
            }
        }
    }
    Ok(Some(StartedRequest {
        client_id,
        method: req_method,
        reply,
        remaining_send,
        limit,
    }))
}

pub(super) fn try_park_request_waiter_ref(
    cx: Context,
    args: &[Value],
    waiter: super::ProtoWaiter,
) -> Result<super::ParkOutcome, ()> {
    let Some(Value::U64(client_id)) = args.first() else {
        return Ok(super::ParkOutcome::Immediate(Err(
            "invalid HTTP/2 request arguments".into(),
        )));
    };
    let client = match cx.get::<Client>(*client_id) {
        Ok(c) => c,
        Err(e) => return Ok(super::ParkOutcome::Immediate(Err(e))),
    };
    match try_start_request_ref(&cx, &client, args) {
        Ok(Some(started)) => {
            let mut guard = client.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                drop(guard);
                return Ok(super::ParkOutcome::Immediate(Err(
                    "HTTP/2 connection closed".into(),
                )));
            }
            guard.pending.push(ClientInFlight {
                waiter,
                cx,
                method: started.method,
                limit: started.limit,
                remaining_send: started.remaining_send,
                phase: InFlightPhase::AwaitingHead(started.reply),
            });
            drop(guard);
            client.inbox.notify.notify_one();
            Ok(super::ParkOutcome::Parked)
        }
        Ok(None) => Err(()),
        Err(result) => Ok(super::ParkOutcome::Immediate(result)),
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn try_park_request(
    cx: Context,
    args: Vec<Value>,
    hub: Arc<super::ProtocolHub>,
    shared: Arc<super::Shared>,
    job: super::Job,
    active: super::ActiveOpGuard,
) -> Result<(), (Context, Vec<Value>, super::Job)> {
    if !job.unbounded_accept
        && job.deadline < std::time::Instant::now() + std::time::Duration::from_millis(60)
    {
        return Err((cx, args, job));
    }
    let client_id = match args.first() {
        Some(Value::U64(id)) => *id,
        _ => {
            hub.finish_job(job, Err("invalid HTTP/2 request arguments".into()), Some(cx));
            return Ok(());
        }
    };
    let client = match cx.get::<Client>(client_id) {
        Ok(c) => c,
        Err(e) => {
            hub.finish_job(job, Err(e), Some(cx));
            return Ok(());
        }
    };
    match try_start_request_with_client(&cx, &client, args) {
        StartRequestOutcome::Started(started) => {
            let mut guard = client.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                drop(guard);
                hub.finish_job(job, Err("HTTP/2 connection closed".into()), None);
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
                method: started.method,
                limit: started.limit,
                remaining_send: started.remaining_send,
                phase: InFlightPhase::AwaitingHead(started.reply),
            });
            drop(guard);
            client.inbox.notify.notify_one();
            Ok(())
        }
        StartRequestOutcome::Finished(result) => {
            hub.finish_job(job, result, Some(cx));
            Ok(())
        }
        StartRequestOutcome::Defer(returned_args) => Err((cx, returned_args, job)),
    }
}

pub(super) fn try_run_sync(
    cx: &mut Context,
    op: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    match (op, args) {
        ("local_addr", [Value::U64(id)]) => Some((|| {
            let listener = cx.get::<Listener>(*id)?;
            Ok(Value::Text(
                listener.tcp.local_addr().map_err(error)?.to_string(),
            ))
        })()),
        ("accept_request", [Value::U64(id)]) => {
            let server = match cx.get::<Server>(*id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let mut guard = server.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(incoming) = guard.queue.pop_front() {
                drop(guard);
                Some(cx.insert_transient(incoming))
            } else if guard.closed {
                Some(Err("HTTP/2 connection closed".into()))
            } else {
                None
            }
        }
        ("read_request", [Value::U64(id)]) => {
            let incoming = match cx.get::<Incoming>(*id) {
                Ok(inc) => inc,
                Err(e) => return Some(Err(e)),
            };
            incoming.try_read_sync(cx.limit())
        }
        ("respond", [Value::U64(id), Value::U64(status), headers, Value::Bytes(body)]) => {
            if body.len() > cx.limit() {
                return Some(Err("HTTP/2 response exceeds byte limit".into()));
            }
            let status = match u16::try_from(*status)
                .map_err(error)
                .and_then(|s| StatusCode::from_u16(s).map_err(error))
            {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            if status.is_informational() {
                return Some(Err("HTTP/2 response requires a final status".into()));
            }
            let headers = match http_fields::headers_ref(headers) {
                Ok(h) => h,
                Err(e) => return Some(Err(e)),
            };
            let incoming = match cx.get::<Incoming>(*id) {
                Ok(inc) => inc,
                Err(e) => return Some(Err(e)),
            };
            if let Err(e) = http_fields::check_body(&headers, body.len(), Some((&incoming.method, status))) {
                return Some(Err(e));
            }
            let payload = shared_to_h2_bytes(body.clone());
            let result = incoming.try_respond_sync(status, headers, payload)?;
            if let Err(e) = cx.close(*id) {
                return Some(Err(e));
            }
            Some(result.map(|()| Value::Bool(true)))
        }
        _ => None,
    }
}

pub(super) async fn run(cx: &mut Context, op: &str, args: Vec<Value>) -> Result<Value, String> {
    match op {
        "listen" => {
            let Ok([Value::Text(addr), Value::Text(cert), Value::Text(key)]) =
                <[Value; 3]>::try_from(args)
            else {
                return Err("invalid HTTP/2 listener arguments".into());
            };
            cx.insert(Listener::bind(&addr, &cert, &key).await?)
        }
        "local_addr" | "accept" => {
            let Ok([Value::U64(id)]) = <[Value; 1]>::try_from(args) else {
                return Err("expected HTTP/2 listener".into());
            };
            let listener = cx.get::<Listener>(id)?;
            if op == "local_addr" {
                return Ok(Value::Text(
                    listener.tcp.local_addr().map_err(error)?.to_string(),
                ));
            }
            cx.insert(listener.accept(cx.tick_receiver()).await?)
        }
        "connect" => {
            let Ok([Value::Text(addr), Value::Text(name), Value::Text(ca)]) =
                <[Value; 3]>::try_from(args)
            else {
                return Err("invalid HTTP/2 connection arguments".into());
            };
            cx.insert(Client::connect(&addr, &name, &ca, cx.tick_receiver()).await?)
        }
        "request" => {
            let Ok(
                [Value::U64(id), Value::Text(method), Value::Text(uri), headers, Value::Bytes(body)],
            ) = <[Value; 5]>::try_from(args)
            else {
                return Err("invalid HTTP/2 request arguments".into());
            };
            let client = cx.get::<Client>(id)?;
            let head = request_head(&method, &uri, http_fields::headers(headers)?)?;
            let (head, body) = client.request(head, shared_to_h2_bytes(body), cx.limit()).await?;
            Ok(http_fields::response(head.status, &head.headers, body))
        }
        "accept_request" => {
            let Ok([Value::U64(id)]) = <[Value; 1]>::try_from(args) else {
                return Err("expected HTTP/2 server session".into());
            };
            let server = cx.get::<Server>(id)?;
            let incoming = server.recv().await.ok_or("HTTP/2 connection closed")?;
            cx.insert_transient(incoming)
        }
        "read_request" => {
            let Ok([Value::U64(id)]) = <[Value; 1]>::try_from(args) else {
                return Err("expected HTTP/2 request".into());
            };
            cx.get::<Incoming>(id)?.read(cx.limit()).await
        }
        "respond" => {
            let Ok([Value::U64(id), Value::U64(status), headers, Value::Bytes(body)]) =
                <[Value; 4]>::try_from(args)
            else {
                return Err("invalid HTTP/2 response arguments".into());
            };
            if body.len() > cx.limit() {
                return Err("HTTP/2 response exceeds byte limit".into());
            }
            let status =
                StatusCode::from_u16(u16::try_from(status).map_err(error)?).map_err(error)?;
            if status.is_informational() {
                return Err("HTTP/2 response requires a final status".into());
            }
            let headers = http_fields::headers(headers)?;
            let incoming = cx.get::<Incoming>(id)?;
            http_fields::check_body(&headers, body.len(), Some((&incoming.method, status)))?;
            let result = incoming.respond(status, headers, shared_to_h2_bytes(body)).await;
            cx.close(id)?;
            result?;
            Ok(Value::Bool(true))
        }
        _ => Err("unknown HTTP/2 operation".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const CERT: &str = include_str!("../../../../../examples/http-service/tls/cert.pem");
    const KEY: &str = include_str!("../../../../../examples/http-service/tls/key.pem");
    const CA: &str = include_str!("../../../../../examples/http-service/tls/ca.pem");

    fn text(s: &str) -> Value {
        Value::Text(s.to_string())
    }
    fn pairs(parts: &[&[u8]]) -> Value {
        Value::Vector {
            capacity: parts.len(),
            elements: parts.iter().map(|p| Value::Bytes(p.to_vec().into())).collect(),
        }
    }
    fn handle(value: Value) -> u64 {
        let Value::U64(id) = value else {
            panic!("missing handle")
        };
        id
    }
    async fn exchange(tls: bool) {
        let limit = 160 * 1024;
        let mut server = Context::test("http2", limit);
        let mut client = Context::test("http2", limit);
        let listener = run(
            &mut server,
            "listen",
            vec![
                text("127.0.0.1:0"),
                text(if tls { CERT } else { "" }),
                text(if tls { KEY } else { "" }),
            ],
        )
        .await
        .unwrap();
        let addr = run(&mut server, "local_addr", vec![listener.clone()])
            .await
            .unwrap();
        let (s, c) = tokio::join!(
            run(&mut server, "accept", vec![listener.clone()]),
            run(
                &mut client,
                "connect",
                vec![
                    addr,
                    text(if tls { "localhost" } else { "" }),
                    text(if tls { CA } else { "" })
                ]
            ),
        );
        let (s, c) = (s.unwrap(), c.unwrap());
        let body = vec![7; 128 * 1024];
        let serving = async {
            let id = run(&mut server, "accept_request", vec![s.clone()])
                .await
                .unwrap();
            let request = run(&mut server, "read_request", vec![id.clone()])
                .await
                .unwrap();
            assert_eq!(
                request,
                pairs(&[
                    b"POST",
                    b"https://localhost/large",
                    &body,
                    b"x-test",
                    b"a",
                    b"x-test",
                    b"b"
                ])
            );
            assert!(run(&mut server, "read_request", vec![id.clone()])
                .await
                .is_err());
            run(
                &mut server,
                "respond",
                vec![
                    id.clone(),
                    Value::U64(201),
                    pairs(&[b"x-reply", b"yes"]),
                    Value::Bytes(body.clone().into()),
                ],
            )
            .await
            .unwrap();
            assert!(run(&mut server, "read_request", vec![id]).await.is_err());
        };
        let requesting = run(
            &mut client,
            "request",
            vec![
                c.clone(),
                text("POST"),
                text("https://localhost/large"),
                pairs(&[b"x-test", b"a", b"x-test", b"b"]),
                Value::Bytes(body.clone().into()),
            ],
        );
        let ((), reply) = tokio::join!(serving, requesting);
        assert_eq!(reply.unwrap(), pairs(&[b"201", &body, b"x-reply", b"yes"]));

        // Both requests must arrive before either gets a response.
        let session = client.get::<Client>(handle(c.clone())).unwrap();
        let send = |path: &str| {
            session.request(
                request_head("GET", path, HeaderMap::new()).unwrap(),
                Bytes::new(),
                limit,
            )
        };
        let reply_both = async {
            let first = run(&mut server, "accept_request", vec![s.clone()])
                .await
                .unwrap();
            let second = run(&mut server, "accept_request", vec![s.clone()])
                .await
                .unwrap();
            for id in [second, first] {
                run(
                    &mut server,
                    "respond",
                    vec![id, Value::U64(204), pairs(&[]), Value::Bytes(vec![].into())],
                )
                .await
                .unwrap();
            }
        };
        let (a, b, ()) = tokio::join!(
            send("https://localhost/a"),
            send("https://localhost/b"),
            reply_both
        );
        assert_eq!(a.unwrap().0.status, StatusCode::NO_CONTENT);
        assert_eq!(b.unwrap().0.status, StatusCode::NO_CONTENT);
        assert!(run(
            &mut client,
            "request",
            vec![
                c.clone(),
                text("POST"),
                text("http://localhost/"),
                pairs(&[b"content-length", b"99"]),
                Value::Bytes(vec![1].into())
            ]
        )
        .await
        .is_err());
        for (method, status) in [("HEAD", 200), ("GET", 304), ("GET", 204)] {
            let request = run(
                &mut client,
                "request",
                vec![
                    c.clone(),
                    text(method),
                    text("http://localhost/"),
                    pairs(&[]),
                    Value::Bytes(vec![].into()),
                ],
            );
            let reply = async {
                let incoming = run(&mut server, "accept_request", vec![s.clone()])
                    .await
                    .unwrap();
                let args = |headers, data| {
                    vec![
                        incoming.clone(),
                        Value::U64(status),
                        headers,
                        Value::Bytes(data),
                    ]
                };
                assert!(run(&mut server, "respond", args(pairs(&[]), vec![1].into()))
                    .await
                    .is_err());
                let mut head = pairs(&[b"content-length", b"1234"]);
                if status == 204 {
                    assert!(run(&mut server, "respond", args(head, vec![].into()))
                        .await
                        .is_err());
                    head = pairs(&[]);
                }
                run(&mut server, "respond", args(head, vec![].into()))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(request, reply);
            assert!(result.is_ok(), "{result:?}");
        }
        assert!(client.close(handle(c)).unwrap());
        assert!(server.close(handle(s)).unwrap());
        assert!(server.close(handle(listener)).unwrap());
    }

    #[tokio::test]
    async fn http2_reuses_and_multiplexes_plain_and_verified_tls_sessions() {
        for tls in [false, true] {
            tokio::time::timeout(Duration::from_secs(8), exchange(tls))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn http2_rejection_does_not_wait_for_an_unconsumed_upload() {
        tokio::time::timeout(Duration::from_secs(4), async {
            let listener = Listener::bind("127.0.0.1:0", "", "").await.unwrap();
            let addr = listener.tcp.local_addr().unwrap().to_string();
            let (server, client) = tokio::join!(listener.accept(None), Client::connect(&addr, "", "", None));
            let (server, client) = (server.unwrap(), client.unwrap());
            for keep_unread in [false, true] {
                let uploading = client.request(
                    request_head("POST", "http://localhost/upload", HeaderMap::new()).unwrap(),
                    Bytes::from(vec![0u8; 240_000]),
                    240_000,
                );
                let (done, done_rx) = tokio::sync::oneshot::channel();
                let rejecting = async {
                    let req = server.recv().await.unwrap();
                    req.respond(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        HeaderMap::new(),
                        Bytes::from_static(b"limit"),
                    )
                    .await
                    .unwrap();
                    if keep_unread {
                        let _ = done_rx.await;
                    }
                    drop(req);
                };
                let receive = async {
                    let (head, body) = uploading.await.unwrap();
                    assert_eq!(head.status, StatusCode::PAYLOAD_TOO_LARGE);
                    assert_eq!(body.as_slice(), b"limit");
                    let _ = done.send(());
                };
                tokio::join!(rejecting, receive);
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn http2_enforces_body_limit_and_peer_identity() {
        tokio::time::timeout(Duration::from_secs(6), async {
            let listener = Listener::bind("127.0.0.1:0", CERT, KEY).await.unwrap();
            let addr = listener.tcp.local_addr().unwrap().to_string();
            let (server, client) = tokio::join!(
                listener.accept(None),
                Client::connect(&addr, "other.example", CA, None)
            );
            assert!(client.is_err() && server.is_err());
            let (server, client) =
                tokio::join!(listener.accept(None), Client::connect(&addr, "localhost", CA, None));
            let (server, client) = (server.unwrap(), client.unwrap());
            let send = client.request(
                request_head("GET", "https://localhost/", HeaderMap::new()).unwrap(),
                Bytes::new(),
                3,
            );
            let answer = async {
                server
                    .recv()
                    .await
                    .unwrap()
                    .respond(StatusCode::OK, HeaderMap::new(), Bytes::from(vec![0u8; 4]))
                    .await
                    .unwrap();
            };
            let (result, ()) = tokio::join!(send, answer);
            assert!(result.unwrap_err().contains("byte limit"));
        })
        .await
        .unwrap();
    }
}
