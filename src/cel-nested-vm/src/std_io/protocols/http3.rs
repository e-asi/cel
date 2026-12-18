//! Bounded HTTP/3 requests over authenticated QUIC connections.
use super::{http_fields, Context, Value};
use bytes::{Buf, Bytes};
use h3::{error::Code, server::RequestResolver};
use http::{Method, Request, Response, Uri};
use quinn::{
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    Connection, Endpoint, TransportConfig, VarInt,
};
use std::{fmt::Display, future::Future, net::SocketAddr, pin::Pin, sync::Arc, task::{Context as TaskContext, Poll, Waker}};
use tokio::{
    sync::{mpsc, Mutex},
    task::JoinHandle,
};

const MAX_FIELDS: u64 = 256 * 1024;
const MAX_STREAMS: u32 = 4096;
type Resolver = RequestResolver<h3_quinn::Connection, Bytes>;
type Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type SendHalf = h3::server::RequestStream<h3_quinn::SendStream<Bytes>, Bytes>;
type RecvHalf = h3::server::RequestStream<h3_quinn::RecvStream, Bytes>;
type Result<T> = std::result::Result<T, String>;

fn error(e: impl Display) -> String {
    e.to_string()
}

fn transport() -> Arc<TransportConfig> {
    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(MAX_STREAMS.into())
        .max_concurrent_uni_streams(8u32.into())
        .stream_receive_window((2 * 1024 * 1024u32).into())
        .receive_window((16 * 1024 * 1024u32).into())
        .send_window(16 * 1024 * 1024)
        .datagram_receive_buffer_size(None)
        .datagram_send_buffer_size(0);
    Arc::new(transport)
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
        .incoming_buffer_size_total(32 * 1024 * 1024);
    Ok(Listener(Endpoint::server(cfg, address).map_err(error)?))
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

struct Client {
    sender: Sender,
    _driver: Driver,
    _endpoint: Endpoint,
}

async fn connect(address: SocketAddr, server_name: &str, ca: &str) -> Result<Client> {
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
    let endpoint = Endpoint::client(bind_addr).map_err(error)?;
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
    let task = tokio::spawn(async move {
        driver.wait_idle().await;
    });
    Ok(Client {
        sender,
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

struct Server {
    requests: Mutex<mpsc::Receiver<Result<Resolver>>>,
    pending_resolve: std::sync::Mutex<Option<PendingResolve>>,
    _driver: Driver,
}

async fn accept(listener: &Listener) -> Result<Server> {
    let incoming = listener.0.accept().await.ok_or("HTTP/3 listener closed")?;
    let connection = incoming.await.map_err(error)?;
    let mut server = h3::server::builder()
        .max_field_section_size(MAX_FIELDS)
        .build(h3_quinn::Connection::new(connection.clone()))
        .await
        .map_err(error)?;
    let (tx, rx) = mpsc::channel(MAX_STREAMS as usize);
    let transport = connection.clone();
    let task = tokio::spawn(async move {
        loop {
            let next = match server.accept().await {
                Ok(Some(resolver)) => Ok(resolver),
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.try_send(Err(error(e)));
                    break;
                }
            };
            match tx.try_send(next) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => break,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // An unresolved h3 resolver has no public per-stream reject
                    // API. End this overloaded session without parking its driver
                    // or leaving the stream in h3's ongoing-request set.
                    let overload =
                        VarInt::try_from(Code::H3_EXCESSIVE_LOAD.value()).expect("valid QUIC code");
                    transport.close(overload, b"request queue full");
                    break;
                }
            }
        }
    });
    Ok(Server {
        requests: Mutex::new(rx),
        pending_resolve: std::sync::Mutex::new(None),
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

struct Incoming {
    method: Method,
    reader: std::sync::Mutex<Option<(Request<()>, RecvHalf, Vec<u8>)>>,
    writer: std::sync::Mutex<Option<SendGuard<SendHalf>>>,
}

impl Incoming {
    fn from_resolved(
        head: Request<()>,
        stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    ) -> Self {
        let (send, recv) = stream.split();
        Self {
            method: head.method().clone(),
            reader: std::sync::Mutex::new(Some((head, recv, Vec::new()))),
            writer: std::sync::Mutex::new(Some(SendGuard::new(send, SendHalf::stop_stream))),
        }
    }
}

fn try_next_request_sync(server: &Server) -> Option<Result<Incoming>> {
    let mut pending_guard = server.pending_resolve.try_lock().ok()?;
    let mut fut = match pending_guard.take() {
        Some(f) => f,
        None => {
            let mut rx = server.requests.try_lock().ok()?;
            match rx.try_recv() {
                Ok(Ok(resolver)) => Box::pin(resolver.resolve_request()),
                Ok(Err(e)) => return Some(Err(e)),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return Some(Err("HTTP/3 session closed".into()));
                }
                Err(mpsc::error::TryRecvError::Empty) => return None,
            }
        }
    };
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    match fut.as_mut().poll(&mut tcx) {
        Poll::Ready(Ok((head, stream))) => Some(Ok(Incoming::from_resolved(head, stream))),
        Poll::Ready(Err(e)) => Some(Err(error(e))),
        Poll::Pending => {
            *pending_guard = Some(fut);
            None
        }
    }
}

async fn next_request(server: &Server) -> Result<Incoming> {
    let pending = server
        .pending_resolve
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let (head, stream) = if let Some(fut) = pending {
        fut.await.map_err(error)?
    } else {
        let resolver = server
            .requests
            .lock()
            .await
            .recv()
            .await
            .ok_or("HTTP/3 session closed")??;
        // Resolve headers outside the queue lock so slow streams do not stall their peers.
        resolver.resolve_request().await.map_err(error)?
    };
    Ok(Incoming::from_resolved(head, stream))
}

fn append(body: &mut Vec<u8>, mut chunk: impl Buf, limit: usize) -> Result<()> {
    if chunk.remaining() > limit.saturating_sub(body.len()) {
        return Err("HTTP/3 body exceeds byte limit".into());
    }
    while chunk.has_remaining() {
        let bytes = chunk.chunk();
        body.extend_from_slice(bytes);
        chunk.advance(bytes.len());
    }
    Ok(())
}

fn try_read_request_sync(incoming: &Incoming, limit: usize) -> Option<Result<Value>> {
    let mut guard = incoming.reader.lock().unwrap_or_else(|e| e.into_inner());
    let Some((head, mut recv, mut body)) = guard.take() else {
        return Some(Err("HTTP/3 request already read".into()));
    };
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    loop {
        match recv.poll_recv_data(&mut tcx) {
            Poll::Ready(Ok(Some(chunk))) => {
                if let Err(err) = append(&mut body, chunk, limit) {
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
            if let Err(err) = http_fields::check_body(head.headers(), body.len(), None) {
                return Some(Err(err));
            }
            Some(Ok(http_fields::request(
                head.method(),
                head.uri(),
                head.headers(),
                body,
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
        if prealloc > 0 {
            body.reserve(prealloc);
        }
    }
    while let Some(chunk) = recv.recv_data().await.map_err(error)? {
        if let Err(err) = append(&mut body, chunk, limit) {
            recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
            return Err(err);
        }
    }
    recv.recv_trailers().await.map_err(error)?;
    http_fields::check_body(head.headers(), body.len(), None)?;
    Ok(http_fields::request(
        head.method(),
        head.uri(),
        head.headers(),
        body,
    ))
}

async fn respond(incoming: &Incoming, head: Response<()>, body: Bytes) -> Result<()> {
    let mut writer = incoming
        .writer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or("HTTP/3 request already answered")?;
    let stream = &mut writer.stream;
    stream.send_response(head).await.map_err(error)?;
    if !body.is_empty() {
        stream.send_data(body).await.map_err(error)?;
    }
    stream.finish().await.map_err(error)?;
    writer.finished = true;
    if let Some((_, mut unread, _)) = incoming.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
        // A final response can complete before a large request has been uploaded.
        unread.stop_sending(Code::H3_NO_ERROR);
    }
    Ok(())
}

async fn exchange(
    client: &Client,
    head: Request<()>,
    body: Bytes,
    limit: usize,
) -> Result<Value> {
    if body.len() > limit {
        return Err("HTTP/3 body exceeds byte limit".into());
    }
    http_fields::check_body(head.headers(), body.len(), None)?;
    let method = head.method().clone();
    let mut sender = client.sender.clone();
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
        let mut body = Vec::with_capacity(prealloc);
        while let Some(chunk) = recv.recv_data().await.map_err(error)? {
            if let Err(err) = append(&mut body, chunk, limit) {
                recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
                return Err(err);
            }
        }
        recv.recv_trailers().await.map_err(error)?;
        http_fields::check_body(head.headers(), body.len(), Some((&method, head.status())))?;
        Ok(http_fields::response(head.status(), head.headers(), body))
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
                Ok(incoming) => Some(cx.insert(incoming)),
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
            cx.insert(connect(addr.parse().map_err(error)?, &name, &ca).await?)
        }
        "accept" => {
            let [Value::U64(id)] = args(argv)? else {
                return Err(invalid.into());
            };
            let listener = cx.get::<Listener>(id)?;
            cx.insert(accept(&listener).await?)
        }
        "accept_request" => {
            let [Value::U64(id)] = args(argv)? else {
                return Err(invalid.into());
            };
            let server = cx.get::<Server>(id)?;
            cx.insert(next_request(&server).await?)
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
            drop(incoming.writer.lock().unwrap().take().unwrap());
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
                tokio::join!(accept(&listener), connect(addr, name, ca))
            })
            .await
            .expect("TLS verification timeout");
            assert!(server.is_err());
            assert!(client.is_err());
        }
    }
}
